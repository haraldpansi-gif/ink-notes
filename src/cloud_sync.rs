//! Built-in sync of the notebooks with a Nextcloud server (Issue #49, stage 2).
//!
//! The local folder stays the working copy: the app reads and writes it as before and works
//! offline. A background thread compares it with the folder `ink-notes` on the server every
//! 30 seconds and shortly after saving, using what both sides looked like after the last sync
//! (`nextcloud-sync.json`):
//! - changed on one side only: copied to the other side
//! - changed on both sides: manifests and `library.json` are merged; pages are merged stroke
//!   by stroke (`page_merge`, Issue #69) with the page as of the last pass (kept in
//!   `.sync-base`) as common ancestor. Only a page that can't be merged keeps the server's
//!   version as a conflict copy next to it, which becomes a page of its own once the notebook
//!   is open (see `disk_watch.rs`), so nothing is lost
//! - deleted on one side and unchanged on the other: deleted there too, locally into `.trash`,
//!   on the server into its trash bin; a change wins over a deletion
//!
//! Only the notebook files themselves travel (manifests, pages, images, open markers,
//! presences); lock files, backups and the trash stay local. While the open notebook has
//! unsaved changes, changes from the server to it wait for the next pass, so saving can't
//! overwrite them.
//!
//! Notebooks others shared with me (Issue #69) are synced in passes of their own, each with
//! its shared folder, into local folders named `@share-<id>`; the pass of my own folder leaves
//! them out.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::nextcloud::{self, Account, Entry, Error, Expect, Remote};
use crate::storage;
use crate::t;

/// Time between two passes.
pub const INTERVAL: Duration = Duration::from_secs(30);
/// Time between two passes while a shared notebook is open, so the others' strokes and
/// where they are show up soon (Issue #69).
const SHARED_INTERVAL: Duration = Duration::from_secs(10);
/// Wait after saving before syncing, so a burst of saves goes up in one pass.
const AFTER_SAVE: Duration = Duration::from_secs(2);
/// A file whose size and time are as after the last pass counts as unchanged, unless its time
/// is this recent: file times are only as fine as the kernel clock tick, so a file rewritten
/// right after we looked could keep its time.
const SETTLED: Duration = Duration::from_secs(2);
/// How long the app waits for the sign-in in the browser.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20 * 60);

// ---------------------------------------------------------------------------------------------
// Which files travel

fn is_notebook_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['\\', ':'])
        && !name.chars().any(char::is_control)
}

/// Files that are synced, as `/`-separated paths below the storage folder.
pub fn is_synced_file(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["library.json" | "stamps.json"] => true,
        [notebook, name] => {
            is_notebook_name(notebook)
                && (*name == "manifest.json"
                    || *name == storage::OPEN_MARKER_FILE
                    || crate::presence::is_presence_file(name)
                    || crate::disk_watch::page_file_id(name).is_some())
        }
        [notebook, "assets", name] => {
            is_notebook_name(notebook) && crate::assets::is_valid_asset_name(name)
        }
        _ => false,
    }
}

fn is_synced_dir(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [notebook] | [notebook, "assets"] => is_notebook_name(notebook),
        _ => false,
    }
}

/// Files merged field by field when both sides changed them.
fn is_merged_file(path: &str) -> bool {
    path == "library.json" || path.ends_with("/manifest.json")
}

/// Local folder with the content of every page as both sides had it after the last pass,
/// named by its hash: the common ancestor when a page changed on both sides (Issue #69).
/// Not synced (it starts with a dot).
const BASE_DIR: &str = ".sync-base";

/// Common-ancestor cache folder: per shared notebook inside `@share-<id>/.sync-base`,
/// otherwise `.sync-base` at the storage root, so separate sync passes never wipe each
/// other's cached bases.
fn base_dir(dir: &Path, only: Option<&str>) -> PathBuf {
    match only {
        Some(name) => dir.join(name).join(BASE_DIR),
        None => dir.join(BASE_DIR),
    }
}

/// Local folders of notebooks others shared with me start with this (Issue #69). They are
/// synced with the shared folder, not with my own `ink-notes`.
pub const SHARED_PREFIX: &str = "@share-";

/// Local folder name of a notebook shared with me.
pub fn shared_folder_name(share_id: &str) -> String {
    let id: String = share_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    format!("{SHARED_PREFIX}{id}")
}

pub fn is_shared_folder(notebook: &str) -> bool {
    notebook.starts_with(SHARED_PREFIX)
}

/// Whether a path belongs to this pass: either the one shared notebook `only`, or everything
/// but shared notebooks.
fn in_scope(path: &str, only: Option<&str>) -> bool {
    let top = path.split('/').next().unwrap_or(path);
    match only {
        Some(name) => top == name,
        None => !is_shared_folder(top),
    }
}

fn is_page_path(path: &str) -> bool {
    crate::disk_watch::page_file_id(path.rsplit('/').next().unwrap_or(path)).is_some()
}

fn local_path(dir: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(dir.to_path_buf(), |p, part| p.join(part))
}

/// Notebook folder a path belongs to.
fn notebook_of(path: &str) -> Option<&str> {
    path.split_once('/').map(|(notebook, _)| notebook)
}

fn hash_bytes(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------------------------------------------------------------------------------------------
// What both sides looked like after the last pass

/// A file as it was on both sides after the last pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub etag: String,
    pub hash: String,
    pub size: u64,
    /// Local modification time (ns since 1970)
    pub mtime: u64,
    /// Content of a merged file, as common ancestor for the next merge
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// Local folder and server folder this state belongs to
    pub local: PathBuf,
    pub remote: String,
    pub files: BTreeMap<String, FileState>,
    /// ETags of server folders whose content in `files` is complete
    pub dirs: BTreeMap<String, String>,
}

impl SyncState {
    pub fn file_path() -> Option<PathBuf> {
        crate::paths::data_dir().map(|d| d.join("nextcloud-sync.json"))
    }

    /// The state for this pair of folders; a fresh one if it belongs to another pair (a fresh
    /// state never deletes anything).
    pub fn load(path: &Path, local: &Path, remote: &str) -> Self {
        fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<SyncState>(&b).ok())
            .filter(|s| s.local == local && s.remote == remote)
            .unwrap_or_else(|| SyncState {
                local: local.to_path_buf(),
                remote: remote.to_string(),
                ..Default::default()
            })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        storage::atomic_write_json(path, self).map_err(|e| e.to_string())
    }

    /// Forgets everything below a notebook folder (its files then count as new).
    fn forget(&mut self, notebook: &str) {
        let prefix = format!("{notebook}/");
        self.files.retain(|p, _| !p.starts_with(&prefix));
        self.dirs
            .retain(|p, _| p != notebook && !p.starts_with(&prefix));
    }
}

// ---------------------------------------------------------------------------------------------
// Looking at both sides

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalFile {
    size: u64,
    mtime: u64,
    hash: String,
    /// Not changed for a while, see [`SETTLED`]
    settled: bool,
}

fn mtime_of(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

fn scan_local(dir: &Path, state: &SyncState, only: Option<&str>) -> BTreeMap<String, LocalFile> {
    fn walk(
        dir: &Path,
        prefix: &str,
        state: &SyncState,
        only: Option<&str>,
        out: &mut BTreeMap<String, LocalFile>,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !in_scope(&path, only) {
                continue;
            }
            if kind.is_dir() && is_synced_dir(&path) {
                walk(&entry.path(), &path, state, only, out);
            } else if kind.is_file() && is_synced_file(&path) {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let (size, mtime) = (meta.len(), mtime_of(&meta));
                let settled = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= SETTLED);
                let known = state
                    .files
                    .get(&path)
                    .filter(|s| settled && s.size == size && s.mtime == mtime);
                let hash = match known {
                    Some(s) => s.hash.clone(),
                    None => match fs::read(entry.path()) {
                        Ok(bytes) => hash_bytes(&bytes),
                        Err(_) => continue,
                    },
                };
                out.insert(
                    path,
                    LocalFile {
                        size,
                        mtime,
                        hash,
                        settled,
                    },
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, "", state, only, &mut out);
    out
}

#[derive(Debug, Default)]
struct RemoteTree {
    files: BTreeMap<String, String>,
    dirs: BTreeMap<String, String>,
    /// The folder didn't exist and was just created
    created: bool,
}

/// Lists the server folder; subfolders whose ETag didn't change since the last pass are taken
/// from the state instead of being listed again.
fn scan_remote(
    remote: &mut dyn Remote,
    state: &SyncState,
    only: Option<&str>,
) -> Result<RemoteTree, Error> {
    let mut tree = RemoteTree::default();
    let Some(entries) = remote.list("")? else {
        remote.mkdir("")?;
        tree.created = true;
        return Ok(tree);
    };
    let mut pending: Vec<Entry> = entries;
    while let Some(entry) = pending.pop() {
        if !in_scope(&entry.path, only) {
            continue;
        }
        if !entry.is_dir {
            if is_synced_file(&entry.path) {
                tree.files.insert(entry.path, entry.etag);
            }
            continue;
        }
        if !is_synced_dir(&entry.path) {
            continue;
        }
        let prefix = format!("{}/", entry.path);
        if state.dirs.get(&entry.path) == Some(&entry.etag) {
            for (path, file) in state.files.range(prefix.clone()..) {
                if !path.starts_with(&prefix) {
                    break;
                }
                tree.files.insert(path.clone(), file.etag.clone());
            }
            for (path, etag) in state.dirs.range(prefix.clone()..) {
                if !path.starts_with(&prefix) {
                    break;
                }
                tree.dirs.insert(path.clone(), etag.clone());
            }
        } else if let Some(children) = remote.list(&entry.path)? {
            pending.extend(children);
        } else {
            continue;
        }
        tree.dirs.insert(entry.path, entry.etag);
    }
    Ok(tree)
}

// ---------------------------------------------------------------------------------------------
// Merging manifests and library.json

/// Three-way merge of two JSON values with their common ancestor: what only one side changed
/// is taken over; lists of pages (objects with `id`) and of plain values are merged by
/// element; numbers changed on both sides take the larger value (page and stroke counters),
/// anything else changed on both sides keeps ours.
pub fn merge_json(base: Option<&Value>, ours: &Value, theirs: &Value) -> Value {
    if ours == theirs {
        return ours.clone();
    }
    if let Some(base) = base {
        if ours == base {
            return theirs.clone();
        }
        if theirs == base {
            return ours.clone();
        }
    }
    match (ours, theirs) {
        (Value::Object(o), Value::Object(t)) => {
            let b = base.and_then(Value::as_object);
            let keys: BTreeSet<&String> = o.keys().chain(t.keys()).collect();
            let mut out = serde_json::Map::new();
            for key in keys {
                let bv = b.and_then(|b| b.get(key));
                let merged = match (o.get(key), t.get(key)) {
                    (Some(ov), Some(tv)) => Some(merge_json(bv, ov, tv)),
                    // Removed on one side: gone unless the other side changed it
                    (Some(v), None) | (None, Some(v)) => (bv != Some(v)).then(|| v.clone()),
                    (None, None) => None,
                };
                if let Some(v) = merged {
                    out.insert(key.clone(), v);
                }
            }
            Value::Object(out)
        }
        (Value::Array(o), Value::Array(t)) => {
            let b = base.and_then(Value::as_array);
            let by_id = |v: &Value| v.get("id").cloned();
            let all = o.iter().chain(t.iter()).chain(b.into_iter().flatten());
            let all: Vec<&Value> = all.collect();
            if all.iter().all(|v| by_id(v).is_some()) {
                merge_list(b, o, t, &|v: &Value| by_id(v).unwrap_or(Value::Null))
            } else if all.iter().all(|v| !v.is_object() && !v.is_array()) {
                merge_list(b, o, t, &|v: &Value| v.clone())
            } else {
                ours.clone()
            }
        }
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) if y > x => theirs.clone(),
            _ => ours.clone(),
        },
        _ => ours.clone(),
    }
}

/// Merges two versions of a list whose elements have a key; keeps our order unless only they
/// reordered the common elements, and puts elements only one side added after their predecessor.
fn merge_list(
    base: Option<&Vec<Value>>,
    ours: &[Value],
    theirs: &[Value],
    key: &dyn Fn(&Value) -> Value,
) -> Value {
    let find = |list: &[Value], k: &Value| list.iter().find(|v| key(v) == *k).cloned();
    let base_list: &[Value] = base.map_or(&[], |b| b.as_slice());

    // If only `theirs` reordered the elements that exist in base, ours and theirs, preserve
    // their order so a concurrent metadata edit on `ours` does not silently undo a page move.
    let use_theirs_order = if !base_list.is_empty() {
        let common = |k: &Value| {
            find(base_list, k).is_some() && find(ours, k).is_some() && find(theirs, k).is_some()
        };
        let base_order: Vec<Value> = base_list.iter().map(key).filter(&common).collect();
        let ours_order: Vec<Value> = ours.iter().map(key).filter(&common).collect();
        let theirs_order: Vec<Value> = theirs.iter().map(key).filter(&common).collect();
        ours_order == base_order && theirs_order != base_order
    } else {
        false
    };

    let mut out: Vec<Value> = Vec::new();
    if use_theirs_order {
        for t in theirs {
            let k = key(t);
            let b = find(base_list, &k);
            match find(ours, &k) {
                Some(o) => out.push(merge_json(b.as_ref(), &o, t)),
                // We removed it: gone unless they changed it
                None if b.as_ref() == Some(t) => {}
                None => out.push(t.clone()),
            }
        }
        for (i, o) in ours.iter().enumerate() {
            let k = key(o);
            if out.iter().any(|v| key(v) == k) {
                continue;
            }
            let in_theirs = theirs.iter().any(|v| key(v) == k);
            let b = find(base_list, &k);
            if in_theirs || b.as_ref() == Some(o) {
                continue;
            }
            let after = ours[..i]
                .iter()
                .rev()
                .find_map(|p| out.iter().position(|v| key(v) == key(p)));
            out.insert(after.map_or(0, |pos| pos + 1), o.clone());
        }
    } else {
        for o in ours {
            let k = key(o);
            let b = find(base_list, &k);
            match find(theirs, &k) {
                Some(t) => out.push(merge_json(b.as_ref(), o, &t)),
                // They removed it: gone unless we changed it
                None if b.as_ref() == Some(o) => {}
                None => out.push(o.clone()),
            }
        }
        for (i, t) in theirs.iter().enumerate() {
            let k = key(t);
            if out.iter().any(|v| key(v) == k) {
                continue;
            }
            let in_ours = ours.iter().any(|v| key(v) == k);
            let b = find(base_list, &k);
            // We removed it: gone unless they changed it
            if in_ours || b.as_ref() == Some(t) {
                continue;
            }
            let after = theirs[..i]
                .iter()
                .rev()
                .find_map(|p| out.iter().position(|v| key(v) == key(p)));
            out.insert(after.map_or(0, |pos| pos + 1), t.clone());
        }
    }
    Value::Array(out)
}

/// Merges two versions of a manifest or `library.json`; `None` if one can't be read.
fn merge_file(path: &str, base: Option<&str>, ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let ours: Value = serde_json::from_slice(ours).ok()?;
    let theirs: Value = serde_json::from_slice(theirs).ok()?;
    let base: Option<Value> = base.and_then(|b| serde_json::from_str(b).ok());
    let merged = merge_json(base.as_ref(), &ours, &theirs);
    // Must still be a valid file
    let valid = if path == "library.json" {
        serde_json::from_value::<crate::library::Library>(merged.clone()).is_ok()
    } else {
        serde_json::from_value::<storage::NotebookManifest>(merged.clone()).is_ok()
    };
    valid.then(|| serde_json::to_vec(&merged).ok()).flatten()
}

// ---------------------------------------------------------------------------------------------
// One pass

/// What the app tells a pass.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// Notebook open in the app
    pub open_notebook: Option<String>,
    /// Only this shared notebook (its pass), otherwise everything but shared notebooks
    pub only: Option<String>,
    /// Nothing goes up (a notebook shared with me for reading only)
    pub read_only: bool,
    /// The open notebook has unsaved changes: changes from the server to it wait
    pub busy: bool,
}

/// What a pass did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub downloaded: Vec<String>,
    pub uploaded: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts: usize,
    pub merged: usize,
    /// Changes left for the next pass
    pub deferred: usize,
}

impl Report {
    /// Something changed in the local folder.
    pub fn changed_local(&self) -> bool {
        !self.downloaded.is_empty() || self.deleted_local > 0 || self.conflicts > 0
    }
}

struct Pass<'a> {
    remote: &'a mut dyn Remote,
    dir: &'a Path,
    state: &'a mut SyncState,
    ctx: &'a Context,
    report: Report,
    /// Server folders known to exist
    remote_dirs: BTreeSet<String>,
    /// ETags of server folders after this pass, `None` once something in them was left over
    dir_etags: BTreeMap<String, String>,
    trash: Option<PathBuf>,
}

/// Moves a file or folder into `.trash` instead of deleting it.
fn to_trash(dir: &Path, from: &Path, name: &str) -> std::io::Result<()> {
    let trash = dir.join(".trash");
    storage::create_secure_dir_all(&trash)?;
    fs::rename(from, trash.join(name))
}

impl Pass<'_> {
    fn leave_for_later(&mut self, path: &str) {
        self.report.deferred += 1;
        let mut dir = path;
        while let Some((parent, _)) = dir.rsplit_once('/') {
            self.dir_etags.remove(parent);
            dir = parent;
        }
    }

    /// Changes from the server to the open notebook wait while it has unsaved changes.
    fn must_wait(&self, path: &str) -> bool {
        self.ctx.busy
            && notebook_of(path).is_some()
            && notebook_of(path) == self.ctx.open_notebook.as_deref()
    }

    /// State of a file with this content. `meta` was read before the content; without it the
    /// file is hashed again next time.
    fn file_state(
        path: &str,
        bytes: &[u8],
        etag: String,
        meta: Option<&fs::Metadata>,
    ) -> FileState {
        FileState {
            etag,
            hash: hash_bytes(bytes),
            size: meta.map_or(bytes.len() as u64, |m| m.len()),
            mtime: meta.map_or(0, mtime_of),
            base: is_merged_file(path).then(|| String::from_utf8_lossy(bytes).into_owned()),
        }
    }

    /// Writes a file unless it changed locally since we looked (`expected` is its hash then,
    /// `None` if it didn't exist).
    fn write_local(&self, path: &str, bytes: &[u8], expected: Option<&str>) -> Result<bool, Error> {
        let target = local_path(self.dir, path);
        let current = fs::read(&target).ok().map(|b| hash_bytes(&b));
        if current.as_deref() != expected {
            return Ok(false);
        }
        storage::atomic_write_file(&target, bytes)
            .map(|_| true)
            .map_err(|e| Error::Other(e.to_string()))
    }

    /// Records a file as it is on both sides now; for a page, its content is kept as common
    /// ancestor for a later merge.
    fn record(&mut self, path: &str, bytes: &[u8], etag: String, meta: Option<&fs::Metadata>) {
        let state = Self::file_state(path, bytes, etag, meta);
        if is_page_path(path) {
            self.keep_base(&state.hash, bytes);
        }
        self.state.files.insert(path.to_string(), state);
    }

    fn keep_base(&self, hash: &str, bytes: &[u8]) {
        let base = base_dir(self.dir, self.ctx.only.as_deref());
        let target = base.join(hash);
        if !target.exists() {
            let _ = storage::create_secure_dir_all(&base)
                .and_then(|_| storage::atomic_write_file(&target, bytes));
        }
    }

    /// The common ancestor of a page, if it was kept.
    fn base_of(&self, path: &str) -> Option<Vec<u8>> {
        let hash = &self.state.files.get(path)?.hash;
        fs::read(base_dir(self.dir, self.ctx.only.as_deref()).join(hash))
            .ok()
            .filter(|bytes| hash_bytes(bytes) == *hash)
    }

    fn ensure_remote_parents(&mut self, path: &str) -> Result<(), Error> {
        let parts: Vec<&str> = path.split('/').collect();
        for i in 1..parts.len() {
            let dir = parts[..i].join("/");
            if !self.remote_dirs.contains(&dir) {
                self.remote.mkdir(&dir)?;
                self.remote_dirs.insert(dir);
            }
        }
        Ok(())
    }

    fn upload(&mut self, path: &str, expect: Expect<'_>) -> Result<(), Error> {
        if self.ctx.read_only {
            return Ok(());
        }
        let source = local_path(self.dir, path);
        let meta = fs::metadata(&source).ok();
        let Ok(bytes) = fs::read(&source) else {
            self.leave_for_later(path);
            return Ok(());
        };
        self.ensure_remote_parents(path)?;
        match self.remote.put(path, &bytes, expect) {
            Ok(etag) => {
                self.record(path, &bytes, etag, meta.as_ref());
                self.report.uploaded += 1;
                Ok(())
            }
            // Changed or created on the server meanwhile: next pass
            Err(Error::PreconditionFailed) => {
                self.leave_for_later(path);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    fn download(
        &mut self,
        path: &str,
        listed_etag: &str,
        local: Option<&str>,
    ) -> Result<(), Error> {
        let (bytes, etag) = match self.remote.get(path) {
            Ok(got) => got,
            Err(Error::NotFound) => {
                self.leave_for_later(path);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let etag = if etag.is_empty() {
            listed_etag.to_string()
        } else {
            etag
        };
        if self.write_local(path, &bytes, local)? {
            self.record(path, &bytes, etag, None);
            self.report.downloaded.push(path.to_string());
        } else {
            self.leave_for_later(path);
        }
        Ok(())
    }

    /// Both sides have the file and at least one changed it (or there is no common state).
    fn reconcile(&mut self, path: &str, local: &LocalFile, listed_etag: &str) -> Result<(), Error> {
        let (theirs, etag) = match self.remote.get(path) {
            Ok(got) => got,
            Err(Error::NotFound) => {
                self.leave_for_later(path);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let etag = if etag.is_empty() {
            listed_etag.to_string()
        } else {
            etag
        };
        let Ok(ours) = fs::read(local_path(self.dir, path)) else {
            self.leave_for_later(path);
            return Ok(());
        };
        if hash_bytes(&ours) != local.hash {
            self.leave_for_later(path);
            return Ok(());
        }
        if hash_bytes(&theirs) == local.hash {
            self.record(path, &ours, etag, None);
            return Ok(());
        }
        if is_merged_file(path) {
            let base = self.state.files.get(path).and_then(|s| s.base.clone());
            if let Some(merged) = merge_file(path, base.as_deref(), &ours, &theirs) {
                if !self.write_local(path, &merged, Some(&local.hash))? {
                    self.leave_for_later(path);
                    return Ok(());
                }
                self.report.merged += 1;
                self.report.downloaded.push(path.to_string());
                return self.upload(path, Expect::Etag(&etag));
            }
        }
        let is_page = is_page_path(path);
        // An empty page (e.g. of the notebook every new installation starts with) gives way
        let blank = |bytes: &[u8]| {
            serde_json::from_slice::<storage::PageData>(bytes).is_ok_and(|p| {
                p.strokes.is_empty() && p.pdf_background.is_none() && p.comments.is_empty()
            })
        };
        if is_page && blank(&ours) && !blank(&theirs) {
            if self.write_local(path, &theirs, Some(&local.hash))? {
                self.record(path, &theirs, etag, None);
                self.report.downloaded.push(path.to_string());
            } else {
                self.leave_for_later(path);
            }
            return Ok(());
        }
        if is_page && !blank(&theirs) {
            // Both versions stroke by stroke (Issue #69); the app loads the result
            let base = self.base_of(path);
            if let Some(merged) = crate::page_merge::merge_page(base.as_deref(), &ours, &theirs) {
                if !self.write_local(path, &merged, Some(&local.hash))? {
                    self.leave_for_later(path);
                    return Ok(());
                }
                self.report.merged += 1;
                self.report.downloaded.push(path.to_string());
                return self.upload(path, Expect::Etag(&etag));
            }
        }
        if is_page && !blank(&theirs) {
            // Keep their page next to ours; disk_watch turns it into a page of its own
            let stem = path.trim_end_matches(".json");
            if self.has_copy(stem, &theirs) {
                // Kept by an earlier pass whose upload didn't go through
                return self.upload(path, Expect::Etag(&etag));
            }
            let ts = unix_now();
            let mut n = 0;
            let copy = loop {
                let name = match n {
                    0 => format!("{stem} (conflict {ts}).json"),
                    n => format!("{stem} (conflict {ts}-{n}).json"),
                };
                if !local_path(self.dir, &name).exists() {
                    break name;
                }
                n += 1;
            };
            storage::atomic_write_file(&local_path(self.dir, &copy), &theirs)
                .map_err(|e| Error::Other(e.to_string()))?;
            self.report.conflicts += 1;
        }
        // Ours goes up (open markers, images with the same name have the same content)
        self.upload(path, Expect::Etag(&etag))
    }

    /// A conflict copy of `stem` with this content exists already (maybe already taken over
    /// as a page, then it ends in `.imported`).
    fn has_copy(&self, stem: &str, content: &[u8]) -> bool {
        let (folder, name) = stem.rsplit_once('/').unwrap_or(("", stem));
        let prefix = format!("{name} (conflict ");
        let Ok(entries) = fs::read_dir(local_path(self.dir, folder)) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
                && fs::read(entry.path()).is_ok_and(|b| b == content)
        })
    }

    fn delete_local(&mut self, path: &str, local: &LocalFile) -> Result<(), Error> {
        let source = local_path(self.dir, path);
        let unchanged = fs::read(&source).ok().map(|b| hash_bytes(&b)) == Some(local.hash.clone());
        if !unchanged {
            self.leave_for_later(path);
            return Ok(());
        }
        // Someone closed the notebook: nothing worth keeping in the trash
        if crate::presence::is_presence_file(path.rsplit('/').next().unwrap_or(path)) {
            if fs::remove_file(&source).is_ok() {
                self.state.files.remove(path);
                self.report.deleted_local += 1;
            } else {
                self.leave_for_later(path);
            }
            return Ok(());
        }
        let trash = self
            .trash
            .get_or_insert_with(|| PathBuf::from(format!("sync_{}", unix_now())))
            .clone();
        let target = local_path(&self.dir.join(".trash").join(trash), path);
        let moved = target
            .parent()
            .map(storage::create_secure_dir_all)
            .unwrap_or(Ok(()))
            .and_then(|_| fs::rename(&source, &target));
        match moved {
            Ok(()) => {
                self.state.files.remove(path);
                self.report.deleted_local += 1;
            }
            Err(_) => self.leave_for_later(path),
        }
        Ok(())
    }

    fn delete_remote(&mut self, path: &str, etag: &str) -> Result<(), Error> {
        if self.ctx.read_only {
            return Ok(());
        }
        match self.remote.delete(path, Some(etag)) {
            Ok(()) => {
                self.state.files.remove(path);
                self.report.deleted_remote += 1;
                Ok(())
            }
            Err(Error::PreconditionFailed) => {
                self.leave_for_later(path);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// A whole notebook vanished on one side.
    fn notebook_deletions(
        &mut self,
        local: &mut BTreeMap<String, LocalFile>,
        remote: &mut RemoteTree,
    ) -> Result<(), Error> {
        let known: BTreeSet<String> = self
            .state
            .files
            .keys()
            .filter_map(|p| notebook_of(p).map(str::to_string))
            .collect();
        for notebook in known {
            let prefix = format!("{notebook}/");
            let under = |p: &String| p.starts_with(&prefix);
            let local_dir = self.dir.join(&notebook);
            let here = local_dir.is_dir();
            let there = remote.dirs.contains_key(&notebook);
            if here && !there {
                // Deleted on the server: here too, unless it's open or changed here
                let changed = local
                    .iter()
                    .filter(|(p, _)| under(p))
                    .any(|(p, f)| self.state.files.get(p).map(|s| &s.hash) != Some(&f.hash));
                if self.ctx.open_notebook.as_deref() != Some(notebook.as_str()) && !changed {
                    let name = format!("{notebook}_{}", unix_now());
                    if to_trash(self.dir, &local_dir, &name).is_ok() {
                        local.retain(|p, _| !under(p));
                        self.report.deleted_local += 1;
                    }
                }
                // Otherwise it goes up again as new
                self.state.forget(&notebook);
            } else if there && !here {
                // Deleted here: on the server too, unless changed there (or for a share:
                // leaving a share deletes the share relationship on the server, never the
                // owner's files, and never re-downloads it even if read-only or changed there)
                let is_share = self.ctx.only.as_deref() == Some(notebook.as_str());
                let theirs: BTreeMap<&String, &String> =
                    remote.files.iter().filter(|(p, _)| under(p)).collect();
                let known: BTreeMap<&String, &String> = self
                    .state
                    .files
                    .iter()
                    .filter(|(p, _)| under(p))
                    .map(|(p, s)| (p, &s.etag))
                    .collect();
                let unchanged = theirs == known;
                if is_share || (unchanged && !self.ctx.read_only) {
                    self.remote.delete(&notebook, None)?;
                    remote.files.retain(|p, _| !under(p));
                    remote.dirs.retain(|p, _| *p != notebook && !under(p));
                    self.remote_dirs.retain(|p| *p != notebook && !under(p));
                    self.report.deleted_remote += 1;
                }
                // Otherwise it comes down again as new
                self.state.forget(&notebook);
            }
        }
        Ok(())
    }
}

/// Brings the local folder `dir` and the server folder in line. The state is updated as far as
/// the pass got, also when it fails; save it in either case.
pub fn run_pass(
    remote: &mut dyn Remote,
    dir: &Path,
    state: &mut SyncState,
    ctx: &Context,
) -> Result<Report, Error> {
    // Rather stop than delete everything on one side: the storage folder is gone (e.g. a
    // drive not mounted) or the folder on the server was removed or renamed
    if !state.files.is_empty() && !dir.is_dir() {
        return Err(Error::Other(t!(
            "Der Speicherort {dir} fehlt. Zur Sicherheit wird nichts gelöscht.",
            dir = dir.display()
        )));
    }
    storage::create_secure_dir_all(dir).map_err(|e| Error::Other(e.to_string()))?;
    let only = ctx.only.as_deref();
    let mut remote_tree = scan_remote(remote, state, only)?;
    let mut local = scan_local(dir, state, only);
    if !state.files.is_empty() && remote_tree.created && !local.is_empty() {
        return Err(Error::Other(
            t!("Der Ordner „ink-notes“ auf dem Server fehlt. Zur Sicherheit wird nichts gelöscht – zum erneuten Hochladen die Verbindung trennen und neu verbinden.")
                .to_string(),
        ));
    }

    let mut pass = Pass {
        remote_dirs: remote_tree.dirs.keys().cloned().collect(),
        dir_etags: BTreeMap::new(),
        remote,
        dir,
        state,
        ctx,
        report: Report::default(),
        trash: None,
    };
    pass.notebook_deletions(&mut local, &mut remote_tree)?;
    // From here on, folder ETags only count again where the pass finishes everything
    pass.dir_etags = remote_tree.dirs.clone();
    pass.state.dirs.clear();

    let paths: BTreeSet<String> = local
        .keys()
        .chain(remote_tree.files.keys())
        .chain(pass.state.files.keys())
        .cloned()
        .collect();
    for path in paths {
        let known = pass.state.files.get(&path).cloned();
        let here = local.get(&path);
        let there = remote_tree.files.get(&path);
        let changed_here = here.map(|f| &f.hash) != known.as_ref().map(|s| &s.hash);
        let changed_there = there != known.as_ref().map(|s| &s.etag);
        match (here, there) {
            (None, None) => {
                pass.state.files.remove(&path);
            }
            (Some(f), Some(_)) if !changed_here && !changed_there => {
                // Remember size and time, so the file needn't be read next time
                if let Some(known) = pass.state.files.get_mut(&path).filter(|_| f.settled) {
                    known.size = f.size;
                    known.mtime = f.mtime;
                }
                // Synced before pages were merged: keep it as common ancestor now
                if is_page_path(&path) && !base_dir(dir, only).join(&f.hash).exists() {
                    if let Ok(bytes) = fs::read(local_path(dir, &path)) {
                        if hash_bytes(&bytes) == f.hash {
                            pass.keep_base(&f.hash, &bytes);
                        }
                    }
                }
            }
            (Some(_), Some(etag)) if !changed_there => pass.upload(&path, Expect::Etag(etag))?,
            (Some(f), Some(etag)) if !changed_here => {
                if pass.must_wait(&path) {
                    pass.leave_for_later(&path);
                } else {
                    pass.download(&path, etag, Some(&f.hash))?;
                }
            }
            (Some(f), Some(etag)) => {
                if pass.must_wait(&path) {
                    pass.leave_for_later(&path);
                } else {
                    pass.reconcile(&path, f, etag)?;
                }
            }
            (Some(f), None) => match known {
                // Deleted on the server, unchanged here
                Some(_) if !changed_here => {
                    if pass.must_wait(&path) {
                        pass.leave_for_later(&path);
                    } else {
                        pass.delete_local(&path, f)?;
                    }
                }
                _ => pass.upload(&path, Expect::New)?,
            },
            (None, Some(etag)) => match known {
                // Deleted here, unchanged on the server
                Some(_) if !changed_there => pass.delete_remote(&path, etag)?,
                _ => {
                    if pass.must_wait(&path) {
                        pass.leave_for_later(&path);
                    } else {
                        pass.download(&path, etag, None)?;
                    }
                }
            },
        }
    }

    let Pass {
        report, dir_etags, ..
    } = pass;
    state.dirs = dir_etags;
    forget_old_bases(dir, only, state);
    Ok(report)
}

/// Removes kept page contents that no page in this scope has any more.
fn forget_old_bases(dir: &Path, only: Option<&str>, state: &SyncState) {
    let Ok(entries) = fs::read_dir(base_dir(dir, only)) else {
        return;
    };
    let used: BTreeSet<&str> = state
        .files
        .iter()
        .filter(|(path, _)| is_page_path(path))
        .map(|(_, s)| s.hash.as_str())
        .collect();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(|n| used.contains(n)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Running in the background

/// Connection and sync status for the interface.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Not connected
    Off,
    /// Looking for the server
    Connecting,
    /// The server's certificate needs the user's confirmation
    Untrusted {
        server: String,
        fingerprint: String,
    },
    /// Waiting for the sign-in in the browser
    WaitingForLogin {
        url: String,
    },
    /// Connected; time of the last finished pass
    Idle {
        last: Option<SystemTime>,
    },
    Syncing,
    Offline(String),
    Failed(String),
}

impl Status {
    pub fn is_connected(&self) -> bool {
        matches!(
            self,
            Status::Idle { .. } | Status::Syncing | Status::Offline(_) | Status::Failed(_)
        )
    }
}

/// Who a notebook is shared with, or who shared it with me (Issue #69).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sharing {
    /// Notebooks shared with me (local folder name) → owner's display name
    pub incoming: BTreeMap<String, String>,
    /// My notebooks → (share id, name of the user or group)
    pub outgoing: BTreeMap<String, Vec<(String, String, bool)>>,
    /// The lists above came from the server (not just empty because not asked yet)
    pub known: bool,
    /// Suggestions for the search in the share dialog: (query, matches)
    pub sharees: Option<(String, Vec<nextcloud::Sharee>)>,
    /// Outcome of the last share or unshare, for the dialog
    pub message: Option<String>,
    /// My display name on the server
    pub display_name: Option<String>,
}

/// Kept in the folder of a notebook shared with me (not synced): who it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareMarker {
    pub share_id: String,
    pub owner: String,
    pub owner_name: String,
    #[serde(default)]
    pub read_only: bool,
}

pub const SHARE_MARKER_FILE: &str = ".share.json";

impl ShareMarker {
    pub fn load(notebook_dir: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(notebook_dir.join(SHARE_MARKER_FILE)).ok()?).ok()
    }
}

/// What the interface shows.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub status: Status,
    /// `user@server` while connected
    pub account: Option<String>,
    /// Connected without encryption (http)
    pub insecure: bool,
    pub sharing: Sharing,
}

impl Default for View {
    fn default() -> Self {
        Self {
            status: Status::Off,
            account: None,
            insecure: false,
            sharing: Sharing::default(),
        }
    }
}

#[derive(Debug)]
struct Shared {
    status: Status,
    local_dir: PathBuf,
    ctx: Context,
    next_pass: Instant,
    /// Set when a pass changed local files
    changed: bool,
    /// Finished sign-in, to be stored by the app
    signed_in: Option<Account>,
    stop: bool,
    /// Counts the started workers. A worker whose pass was still running when the next one
    /// was started must end afterwards, although `stop` is `false` again by then.
    generation: u64,
    sharing: Sharing,
    sharee_seq: u64,
}

impl Shared {
    /// Is the worker of `generation` to end?
    fn retired(&self, generation: u64) -> bool {
        self.stop || self.generation != generation
    }
}

type SharedState = Arc<(Mutex<Shared>, Condvar)>;

/// Sync in the background (owned by the app's main loop).
pub struct CloudSync {
    shared: SharedState,
    account: Option<Account>,
    worker: Option<std::thread::JoinHandle<()>>,
    login_cancel: Option<Arc<AtomicBool>>,
}

fn lock(shared: &SharedState) -> std::sync::MutexGuard<'_, Shared> {
    shared.0.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_status(shared: &SharedState, status: Status) {
    lock(shared).status = status;
}

impl CloudSync {
    /// Starts syncing `local_dir` if an account is stored.
    /// `open_notebook`: the notebook open at startup, known before the first pass, so the
    /// pass can't move it away while the app loads it.
    pub fn new(local_dir: PathBuf, open_notebook: &str) -> Self {
        let mut sync = Self {
            shared: Arc::new((
                Mutex::new(Shared {
                    status: Status::Off,
                    local_dir,
                    ctx: Context {
                        open_notebook: Some(open_notebook.to_string()),
                        ..Context::default()
                    },
                    next_pass: Instant::now(),
                    changed: false,
                    signed_in: None,
                    stop: false,
                    generation: 0,
                    sharing: Sharing::default(),
                    sharee_seq: 0,
                }),
                Condvar::new(),
            )),
            account: None,
            worker: None,
            login_cancel: None,
        };
        if let Some(account) = Account::file_path().and_then(|p| Account::load_from(&p)) {
            sync.start(account);
        }
        sync
    }

    pub fn view(&self) -> View {
        let shared = lock(&self.shared);
        View {
            status: shared.status.clone(),
            account: self.account.as_ref().map(Account::label),
            insecure: self.account.as_ref().is_some_and(Account::is_insecure),
            sharing: shared.sharing.clone(),
        }
    }

    /// Asks the server for users and groups matching `query` (for the share dialog).
    pub fn search_sharees(&self, query: &str) {
        let Some(account) = self.account.clone() else {
            return;
        };
        let query = query.trim().to_string();
        let seq = {
            let mut guard = lock(&self.shared);
            guard.sharee_seq += 1;
            if query.chars().count() < 2 {
                guard.sharing.sharees = None;
                return;
            }
            guard.sharee_seq
        };
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            if lock(&shared).sharee_seq != seq {
                return;
            }
            let found = nextcloud::search_sharees(&account, &query);
            let mut guard = lock(&shared);
            if guard.sharee_seq != seq {
                return;
            }
            match found {
                Ok(list) => guard.sharing.sharees = Some((query, list)),
                Err(err) => guard.sharing.message = Some(err.to_string()),
            }
        });
    }

    /// Shares one of my notebooks with a user or group.
    pub fn share_notebook(&self, notebook: &str, share_with: &str, share_type: u8) {
        let Some(account) = self.account.clone() else {
            return;
        };
        let path = format!("/{}/{notebook}", nextcloud::REMOTE_FOLDER);
        let share_with = share_with.to_string();
        let shared = self.shared.clone();
        lock(&shared).sharing.message = None;
        std::thread::spawn(move || {
            let result = nextcloud::create_share(&account, &path, &share_with, share_type);
            let mut guard = lock(&shared);
            guard.sharing.message = Some(match result {
                Ok(share) => {
                    let name = if share.share_with_name.is_empty() {
                        share.share_with.clone()
                    } else {
                        share.share_with_name.clone()
                    };
                    t!("Geteilt mit {name}", name = name).to_string()
                }
                // The notebook isn't on the server yet
                Err(Error::NotFound) => {
                    t!("Das Notizbuch ist noch nicht auf dem Server – gleich noch einmal versuchen")
                        .to_string()
                }
                Err(err) => t!("Nicht geteilt: {err}", err = err).to_string(),
            });
            guard.next_pass = Instant::now();
            shared.1.notify_all();
        });
    }

    /// Stops sharing one of my notebooks with someone.
    pub fn unshare(&self, share_id: &str) {
        let Some(account) = self.account.clone() else {
            return;
        };
        let share_id = share_id.to_string();
        let shared = self.shared.clone();
        {
            // Gone from the list right away
            let mut guard = lock(&shared);
            guard.sharing.message = None;
            for list in guard.sharing.outgoing.values_mut() {
                list.retain(|(id, ..)| *id != share_id);
            }
        }
        std::thread::spawn(move || {
            let result = nextcloud::delete_share(&account, &share_id);
            let mut guard = lock(&shared);
            if let Err(err) = result {
                guard.sharing.message = Some(err.to_string());
            }
            guard.next_pass = Instant::now();
            shared.1.notify_all();
        });
    }

    fn start(&mut self, account: Account) {
        self.stop_worker();
        let generation = {
            let mut shared = lock(&self.shared);
            shared.stop = false;
            shared.generation += 1;
            shared.status = Status::Idle { last: None };
            shared.next_pass = Instant::now();
            shared.generation
        };
        let shared = self.shared.clone();
        let worker_account = account.clone();
        self.worker = Some(std::thread::spawn(move || {
            worker(shared, worker_account, generation)
        }));
        self.account = Some(account);
    }

    fn stop_worker(&mut self) {
        if let Some(handle) = self.worker.take() {
            lock(&self.shared).stop = true;
            self.shared.1.notify_all();
            // A pass in progress finishes in the background
            drop(handle);
        }
    }

    /// Syncs soon, e.g. after saving or when the window gets the focus again.
    pub fn sync_soon(&self) {
        self.sync_after(AFTER_SAVE);
    }

    pub fn sync_now(&self) {
        self.sync_after(Duration::ZERO);
    }

    fn sync_after(&self, delay: Duration) {
        if self.worker.is_none() {
            return;
        }
        let mut shared = lock(&self.shared);
        let at = Instant::now() + delay;
        if at < shared.next_pass {
            shared.next_pass = at;
            self.shared.1.notify_all();
        }
    }

    /// Another storage folder is used from now on.
    pub fn set_local_dir(&self, dir: PathBuf) {
        lock(&self.shared).local_dir = dir;
        self.sync_now();
    }

    /// Called from the main loop: tells which notebook is open and whether it has unsaved
    /// changes; stores a finished sign-in. Returns true when local files changed.
    pub fn update(&mut self, open_notebook: &str, busy: bool) -> bool {
        let (signed_in, changed) = {
            let mut shared = lock(&self.shared);
            if shared.ctx.open_notebook.as_deref() != Some(open_notebook) {
                shared.ctx.open_notebook = Some(open_notebook.to_string());
            }
            shared.ctx.busy = busy;
            (shared.signed_in.take(), std::mem::take(&mut shared.changed))
        };
        if let Some(account) = signed_in {
            self.login_cancel = None;
            if let Some(path) = Account::file_path() {
                if let Err(err) = account.save_to(&path) {
                    set_status(
                        &self.shared,
                        Status::Failed(t!("Zugang nicht gespeichert: {err}", err = err)),
                    );
                    return changed;
                }
            }
            self.start(account);
        }
        changed
    }

    /// When the main loop should look again (while signing in or syncing).
    pub fn deadline(&self) -> Option<Instant> {
        let busy = matches!(
            lock(&self.shared).status,
            Status::Connecting | Status::WaitingForLogin { .. } | Status::Syncing
        );
        busy.then(|| Instant::now() + Duration::from_millis(500))
    }

    /// Looks for the server and signs in through the browser. `trusted` is the fingerprint of
    /// a certificate the user confirmed.
    pub fn connect(&mut self, input: &str, trusted: Option<String>) {
        let server = match nextcloud::normalize_server(input) {
            Ok(server) => server,
            Err(msg) => {
                set_status(&self.shared, Status::Failed(msg));
                return;
            }
        };
        self.cancel_login();
        let cancel = Arc::new(AtomicBool::new(false));
        self.login_cancel = Some(cancel.clone());
        set_status(&self.shared, Status::Connecting);
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let result = sign_in(&shared, &server, trusted, &cancel);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            match result {
                Ok(account) => {
                    let mut shared = lock(&shared);
                    shared.signed_in = Some(account);
                }
                Err(Error::Untrusted { fingerprint }) => set_status(
                    &shared,
                    Status::Untrusted {
                        server,
                        fingerprint,
                    },
                ),
                Err(err) => set_status(&shared, Status::Failed(err.to_string())),
            }
        });
    }

    pub fn cancel_login(&mut self) {
        if let Some(cancel) = self.login_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if self.account.is_none() {
            set_status(&self.shared, Status::Off);
        }
    }

    /// Stops syncing, forgets the account and revokes its app password. The notebooks stay.
    pub fn disconnect(&mut self) {
        self.cancel_login();
        self.stop_worker();
        if let Some(account) = self.account.take() {
            std::thread::spawn(move || {
                if let Err(err) = nextcloud::revoke(&account) {
                    eprintln!("[Nextcloud] App-Passwort nicht widerrufen: {err}");
                }
            });
        }
        for path in [Account::file_path(), SyncState::file_path()]
            .into_iter()
            .flatten()
        {
            let _ = fs::remove_file(path);
        }
        if let Some(dir) = share_state_dir() {
            let _ = fs::remove_dir_all(dir);
        }
        lock(&self.shared).sharing = Sharing::default();
        set_status(&self.shared, Status::Off);
    }
}

fn sign_in(
    shared: &SharedState,
    server: &str,
    trusted: Option<String>,
    cancel: &AtomicBool,
) -> Result<Account, Error> {
    let client = nextcloud::Client::new(trusted.clone());
    nextcloud::check_server(&client, server)?;
    let flow = nextcloud::start_login(&client, server)?;
    if crate::platform::open_url(&flow.login_url).is_err() {
        eprintln!(
            "[Nextcloud] Browser nicht geöffnet, Anmeldung unter {}",
            flow.login_url
        );
    }
    set_status(
        shared,
        Status::WaitingForLogin {
            url: flow.login_url.clone(),
        },
    );
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Other(String::new()));
        }
        if started.elapsed() > LOGIN_TIMEOUT {
            return Err(Error::Other(
                t!("Anmeldung abgelaufen – bitte erneut verbinden").to_string(),
            ));
        }
        match nextcloud::poll_login(&client, &flow) {
            Ok(Some((login_name, app_password))) => {
                let user_id = nextcloud::user_id(&client, server, &login_name, &app_password)?;
                return Ok(Account {
                    server: server.to_string(),
                    login_name,
                    user_id,
                    app_password,
                    pinned_cert: trusted,
                });
            }
            Ok(None) => {}
            // Briefly offline while switching to the browser (Android): keep waiting
            Err(Error::Offline(_)) => {}
            Err(err) => return Err(err),
        }
    }
}

/// Where the sync states of the notebooks shared with me are kept.
fn share_state_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("nextcloud-shares"))
}

/// Syncs the notebooks shared with me, each with its shared folder, and finds out which of
/// mine are shared. Returns whether local files changed.
fn sync_shares(account: &Account, dir: &Path, ctx: &Context, sharing: &mut Sharing) -> bool {
    let mut changed = false;
    match nextcloud::my_shares(account) {
        Ok(mine) => {
            let prefix = format!("/{}/", nextcloud::REMOTE_FOLDER);
            let mut outgoing: BTreeMap<String, Vec<(String, String, bool)>> = BTreeMap::new();
            for share in mine.into_iter().filter(|s| s.is_folder) {
                let Some(notebook) = share.path.strip_prefix(&prefix) else {
                    continue;
                };
                if notebook.contains('/') {
                    continue;
                }
                let name = if share.share_with_name.is_empty() {
                    share.share_with.clone()
                } else {
                    share.share_with_name.clone()
                };
                outgoing.entry(notebook.to_string()).or_default().push((
                    share.id,
                    name,
                    share.share_type == 1,
                ));
            }
            sharing.outgoing = outgoing;
        }
        Err(err) => {
            eprintln!("[Nextcloud] Freigaben nicht gelesen: {err}");
            return false;
        }
    }
    let incoming = match nextcloud::shares_with_me(account) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("[Nextcloud] Freigaben nicht gelesen: {err}");
            return false;
        }
    };
    let Some(state_dir) = share_state_dir() else {
        return false;
    };
    let incoming: Vec<_> = one_share_per_folder(incoming)
        .into_iter()
        .map(|(name, share, ids)| (adopt_old_folder(dir, name, &ids, ctx, &mut changed), share))
        .collect();
    let current: BTreeSet<String> = incoming.iter().map(|(name, _)| name.clone()).collect();
    let mut names = BTreeMap::new();
    for (name, share) in incoming {
        let Ok(inner) = nextcloud::WebDav::with_folder(account, &share.path) else {
            continue;
        };
        let mut remote = nextcloud::Mounted::new(inner, &name);
        let local = dir.join(&name);
        if !local.is_dir() && !matches!(remote.is_notebook(), Ok(true)) {
            continue;
        }
        let state_path = state_dir.join(format!("{name}.json"));
        let remote_id = format!("{}/{}/share/{name}", account.server, account.user_id);
        let mut state = SyncState::load(&state_path, dir, &remote_id);
        let share_ctx = Context {
            only: Some(name.clone()),
            read_only: !share.can_write(),
            ..ctx.clone()
        };
        match run_pass(&mut remote, dir, &mut state, &share_ctx) {
            Ok(report) => {
                changed |= report.changed_local();
                if report != Report::default() {
                    println!("[Nextcloud] {name}: {report:?}");
                }
            }
            Err(err) => eprintln!("[Nextcloud] {name}: {err}"),
        }
        let _ = storage::create_secure_dir_all(&state_dir);
        if let Err(err) = state.save(&state_path) {
            eprintln!("[Nextcloud] Sync-Stand nicht gespeichert: {err}");
        }
        if local.is_dir() {
            let marker = ShareMarker {
                share_id: share.id.clone(),
                owner: share.owner.clone(),
                owner_name: if share.owner_name.is_empty() {
                    share.owner.clone()
                } else {
                    share.owner_name.clone()
                },
                read_only: !share.can_write(),
            };
            if ShareMarker::load(&local).as_ref() != Some(&marker) {
                let _ = storage::atomic_write_json(&local.join(SHARE_MARKER_FILE), &marker);
                changed = true;
            }
            names.insert(name, marker.owner_name);
        }
    }
    changed |= drop_ended_shares(dir, &current, ctx);
    sharing.incoming = names;
    sharing.known = true;
    changed
}

/// The incoming folder shares, one per shared folder with its local name and the ids of all
/// shares of it: someone in my study group may share a notebook with the group and with me,
/// which must not give two copies of it (Issue #69). The folder can be written if one of the
/// shares allows it.
fn one_share_per_folder(
    shares: Vec<nextcloud::Share>,
) -> Vec<(String, nextcloud::Share, Vec<String>)> {
    let mut by_folder: BTreeMap<String, (nextcloud::Share, Vec<String>)> = BTreeMap::new();
    for share in shares.into_iter().filter(|s| s.is_folder) {
        let key = if share.item.is_empty() {
            share.id.clone()
        } else {
            share.item.clone()
        };
        match by_folder.get_mut(&key) {
            Some((best, ids)) => {
                ids.push(share.id.clone());
                if share.can_write() && !best.can_write() {
                    *best = share;
                }
            }
            None => {
                let ids = vec![share.id.clone()];
                by_folder.insert(key, (share, ids));
            }
        }
    }
    by_folder
        .into_iter()
        .map(|(key, (share, ids))| (shared_folder_name(&key), share, ids))
        .collect()
}

/// Version 0.52.0 named the local folder after the share instead of the shared folder:
/// such a folder is renamed instead of downloaded a second time. While it's open it keeps
/// its old name for now. Returns the name to use.
fn adopt_old_folder(
    dir: &Path,
    name: String,
    share_ids: &[String],
    ctx: &Context,
    changed: &mut bool,
) -> String {
    let old_folders: Vec<String> = share_ids
        .iter()
        .filter(|id| {
            let old = dir.join(shared_folder_name(id));
            ShareMarker::load(&old).is_some_and(|m| &m.share_id == *id)
        })
        .map(|id| shared_folder_name(id))
        .filter(|old_name| *old_name != name)
        .collect();
    if let Some(open) = old_folders
        .iter()
        .find(|old_name| ctx.open_notebook.as_deref() == Some(old_name.as_str()))
    {
        return open.clone();
    }
    for old_name in old_folders {
        if !dir.join(&name).exists() && fs::rename(dir.join(&old_name), dir.join(&name)).is_ok() {
            println!("[Nextcloud] {old_name} → {name}");
            *changed = true;
            // Its sync state names the old folder: start over (the files compare equal)
            if let Some(state_dir) = share_state_dir() {
                let _ = fs::remove_file(state_dir.join(format!("{old_name}.json")));
            }
        }
    }
    name
}

/// Local copies of notebooks that are no longer shared with me (the owner stopped sharing
/// or deleted it) go into `.trash`, except the open one, which waits until it's closed.
fn drop_ended_shares(dir: &Path, current: &BTreeSet<String>, ctx: &Context) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut changed = false;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if !is_shared_folder(&name)
            || current.contains(&name)
            || ctx.open_notebook.as_deref() == Some(name.as_str())
            || ShareMarker::load(&path).is_none()
        {
            continue;
        }
        if to_trash(dir, &path, &format!("{name}_{}", unix_now())).is_ok() {
            println!("[Nextcloud] {name}: nicht mehr geteilt, in den Papierkorb");
            if let Some(state_dir) = share_state_dir() {
                let _ = fs::remove_file(state_dir.join(format!("{name}.json")));
            }
            changed = true;
        }
    }
    changed
}

fn worker(shared: SharedState, account: Account, generation: u64) {
    let Some(state_path) = SyncState::file_path() else {
        set_status(&shared, Status::Failed(t!("Kein Datenordner").to_string()));
        return;
    };
    let mut remote = match nextcloud::WebDav::new(&account) {
        Ok(remote) => remote,
        Err(err) => {
            set_status(&shared, Status::Failed(err.to_string()));
            return;
        }
    };
    let remote_id = format!("{}/{}", account.server, account.user_id);
    loop {
        let (dir, ctx) = {
            let mut guard = lock(&shared);
            loop {
                if guard.retired(generation) {
                    return;
                }
                let now = Instant::now();
                if now >= guard.next_pass {
                    break;
                }
                let wait = guard.next_pass - now;
                guard = shared
                    .1
                    .wait_timeout(guard, wait)
                    .map(|(g, _)| g)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
            guard.status = Status::Syncing;
            guard.next_pass = Instant::now() + INTERVAL;
            (guard.local_dir.clone(), guard.ctx.clone())
        };
        let mut state = SyncState::load(&state_path, &dir, &remote_id);
        let result = run_pass(&mut remote, &dir, &mut state, &ctx);
        if let Err(err) = state.save(&state_path) {
            eprintln!("[Nextcloud] Sync-Stand nicht gespeichert: {err}");
        }
        let mut sharing = lock(&shared).sharing.clone();
        if sharing.display_name.is_none() {
            sharing.display_name = nextcloud::display_name(&account).ok();
        }
        let shares_changed = result.is_ok() && sync_shares(&account, &dir, &ctx, &mut sharing);
        let mut guard = lock(&shared);
        if !guard.retired(generation) {
            // Keep what the dialog got meanwhile
            sharing.sharees = guard.sharing.sharees.take();
            sharing.message = guard.sharing.message.take();
            let open_shared = ctx
                .open_notebook
                .as_deref()
                .is_some_and(|open| is_shared_folder(open) || sharing.outgoing.contains_key(open));
            if open_shared {
                guard.next_pass = guard.next_pass.min(Instant::now() + SHARED_INTERVAL);
            }
            guard.sharing = sharing;
            guard.changed |= shares_changed;
        }
        if guard.retired(generation) {
            return;
        }
        guard.status = match result {
            Ok(report) => {
                if report.changed_local() {
                    guard.changed = true;
                }
                if report != Report::default() {
                    println!("[Nextcloud] {report:?}");
                }
                // Left over: try again soon
                if report.deferred > 0 {
                    guard.next_pass = guard.next_pass.min(Instant::now() + AFTER_SAVE * 2);
                }
                Status::Idle {
                    last: Some(SystemTime::now()),
                }
            }
            Err(Error::Offline(msg)) => Status::Offline(msg),
            Err(err) => Status::Failed(err.to_string()),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn worker_of_an_earlier_start_is_retired() {
        let mut shared = Shared {
            status: Status::Off,
            local_dir: PathBuf::new(),
            ctx: Context::default(),
            next_pass: Instant::now(),
            changed: false,
            signed_in: None,
            stop: false,
            generation: 1,
            sharing: Sharing::default(),
            sharee_seq: 0,
        };
        assert!(!shared.retired(1));
        // Stopped and started again while the pass of worker 1 was still running
        shared.generation = 2;
        assert!(shared.retired(1));
        assert!(!shared.retired(2));
        shared.stop = true;
        assert!(shared.retired(2));
    }

    /// Server folder in memory; folder ETags change with anything inside, like Nextcloud's.
    #[derive(Default)]
    struct FakeRemote {
        files: BTreeMap<String, (Vec<u8>, String)>,
        dirs: BTreeSet<String>,
        exists: bool,
        /// Refuse this many uploads as changed meanwhile
        refuse_puts: usize,
        counter: u64,
        calls: HashMap<&'static str, usize>,
    }

    impl FakeRemote {
        fn new() -> Self {
            Self {
                exists: true,
                ..Default::default()
            }
        }

        fn next_etag(&mut self) -> String {
            self.counter += 1;
            format!("\"e{}\"", self.counter)
        }

        fn set(&mut self, path: &str, content: &str) {
            let etag = self.next_etag();
            self.add_parents(path);
            self.files
                .insert(path.to_string(), (content.as_bytes().to_vec(), etag));
        }

        fn add_parents(&mut self, path: &str) {
            let parts: Vec<&str> = path.split('/').collect();
            for i in 1..parts.len() {
                self.dirs.insert(parts[..i].join("/"));
            }
        }

        fn content(&self, path: &str) -> Option<String> {
            self.files
                .get(path)
                .map(|(b, _)| String::from_utf8_lossy(b).into_owned())
        }

        fn dir_etag(&self, dir: &str) -> String {
            let prefix = format!("{dir}/");
            let etags: String = self
                .files
                .iter()
                .filter(|(p, _)| p.starts_with(&prefix))
                .map(|(p, (_, e))| format!("{p}{e},"))
                .collect();
            hash_bytes(etags.as_bytes())
        }
    }

    impl Remote for FakeRemote {
        fn list(&mut self, dir: &str) -> Result<Option<Vec<Entry>>, Error> {
            *self.calls.entry("list").or_default() += 1;
            if !self.exists || (!dir.is_empty() && !self.dirs.contains(dir)) {
                return Ok(None);
            }
            let prefix = if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            };
            let direct = |p: &String| {
                p.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
            };
            let mut entries: Vec<Entry> = self
                .files
                .iter()
                .filter(|(p, _)| direct(p))
                .map(|(p, (_, e))| Entry {
                    path: p.clone(),
                    is_dir: false,
                    etag: e.clone(),
                })
                .collect();
            for d in self.dirs.iter().filter(|d| direct(d)) {
                entries.push(Entry {
                    path: d.clone(),
                    is_dir: true,
                    etag: self.dir_etag(d),
                });
            }
            Ok(Some(entries))
        }

        fn get(&mut self, path: &str) -> Result<(Vec<u8>, String), Error> {
            *self.calls.entry("get").or_default() += 1;
            self.files.get(path).cloned().ok_or(Error::NotFound)
        }

        fn put(&mut self, path: &str, data: &[u8], expect: Expect<'_>) -> Result<String, Error> {
            *self.calls.entry("put").or_default() += 1;
            if self.refuse_puts > 0 {
                self.refuse_puts -= 1;
                return Err(Error::PreconditionFailed);
            }
            let current = self.files.get(path).map(|(_, e)| e.as_str());
            let ok = match expect {
                Expect::New => current.is_none(),
                Expect::Etag(etag) => current == Some(etag),
            };
            if !ok {
                return Err(Error::PreconditionFailed);
            }
            let parent = path.rsplit_once('/').map(|(p, _)| p);
            if parent.is_some_and(|p| !self.dirs.contains(p)) {
                return Err(Error::Other("no parent".into()));
            }
            let etag = self.next_etag();
            self.files
                .insert(path.to_string(), (data.to_vec(), etag.clone()));
            Ok(etag)
        }

        fn mkdir(&mut self, path: &str) -> Result<(), Error> {
            if path.is_empty() {
                self.exists = true;
            } else {
                self.dirs.insert(path.to_string());
            }
            Ok(())
        }

        fn delete(&mut self, path: &str, etag: Option<&str>) -> Result<(), Error> {
            if let Some(etag) = etag {
                if self.files.get(path).map(|(_, e)| e.as_str()) != Some(etag) {
                    return Err(Error::PreconditionFailed);
                }
            }
            let prefix = format!("{path}/");
            self.files
                .retain(|p, _| p != path && !p.starts_with(&prefix));
            self.dirs.retain(|p| p != path && !p.starts_with(&prefix));
            Ok(())
        }
    }

    struct Device {
        dir: tempfile::TempDir,
        state: SyncState,
        ctx: Context,
    }

    impl Device {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                state: SyncState {
                    local: dir.path().to_path_buf(),
                    remote: "test".into(),
                    ..Default::default()
                },
                dir,
                ctx: Context::default(),
            }
        }

        fn write(&self, path: &str, content: &str) {
            let target = local_path(self.dir.path(), path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, content).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(local_path(self.dir.path(), path)).ok()
        }

        fn remove(&self, path: &str) {
            fs::remove_file(local_path(self.dir.path(), path)).unwrap();
        }

        fn sync(&mut self, remote: &mut FakeRemote) -> Report {
            run_pass(remote, self.dir.path(), &mut self.state, &self.ctx).unwrap()
        }

        fn files(&self) -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
                for e in fs::read_dir(dir).unwrap().flatten() {
                    let name = e.file_name().into_string().unwrap();
                    let path = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    if e.file_type().unwrap().is_dir() {
                        walk(&e.path(), &path, out);
                    } else {
                        out.push(path);
                    }
                }
            }
            walk(self.dir.path(), "", &mut out);
            out.sort();
            out
        }
    }

    fn page(text: &str) -> String {
        format!("{{\"text\":\"{text}\"}}")
    }

    #[test]
    fn reordering_on_one_side_survives_metadata_edit_on_the_other() {
        let base = serde_json::json!({
            "pages": [
                {"id": 1, "title": "A"},
                {"id": 2, "title": "B"},
                {"id": 3, "title": "C"}
            ],
            "page_ids": [1, 2, 3]
        });
        // Gerät B (ours) ändert nur den Titel von Seite 2, Reihenfolge bleibt wie in base
        let ours = serde_json::json!({
            "pages": [
                {"id": 1, "title": "A"},
                {"id": 2, "title": "B neu"},
                {"id": 3, "title": "C"}
            ],
            "page_ids": [1, 2, 3]
        });
        // Gerät A (theirs) schiebt Seite 3 an den Anfang
        let theirs = serde_json::json!({
            "pages": [
                {"id": 3, "title": "C"},
                {"id": 1, "title": "A"},
                {"id": 2, "title": "B"}
            ],
            "page_ids": [3, 1, 2]
        });
        let merged = merge_json(Some(&base), &ours, &theirs);
        assert_eq!(merged["page_ids"], serde_json::json!([3, 1, 2]));
        let ids: Vec<i64> = merged["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![3, 1, 2]);
        assert_eq!(merged["pages"][2]["title"], "B neu");
    }

    #[test]
    fn filters_synced_files() {
        assert!(is_synced_file("library.json"));
        assert!(is_synced_file("stamps.json"));
        assert!(is_synced_file("nb_1/manifest.json"));
        assert!(is_synced_file("nb_1/page_12.json"));
        assert!(is_synced_file("nb_1/.opened_by.json"));
        let asset = format!("nb_1/assets/{}.png", "a".repeat(64));
        assert!(is_synced_file(&asset));
        for local_only in [
            "nb_1/.lock",
            "nb_1/page_1.json.tmp.12.34",
            "nb_1/page_1 (conflict 5).json",
            "nb_1/page_1 (conflict 5).json.imported",
            "nb_1/manifest.json.bak",
            "nb_1/page_1.json.corrupt-5",
            ".trash/nb_1/manifest.json",
            "nb_1/assets/x.png",
            "other.txt",
            "a/b/c/d.json",
        ] {
            assert!(!is_synced_file(local_only), "{local_only}");
        }
    }

    #[test]
    fn copies_new_files_both_ways() {
        let mut server = FakeRemote::new();
        let mut a = Device::new();
        a.write("nb/manifest.json", "{}");
        a.write("nb/page_1.json", &page("a"));
        a.write("nb/.lock", "");
        let report = a.sync(&mut server);
        assert_eq!(report.uploaded, 2);
        assert_eq!(server.content("nb/page_1.json"), Some(page("a")));
        assert!(server.content("nb/.lock").is_none());

        let mut b = Device::new();
        let report = b.sync(&mut server);
        assert_eq!(report.downloaded.len(), 2);
        assert_eq!(b.read("nb/page_1.json"), Some(page("a")));

        // Nothing to do afterwards, and unchanged folders aren't listed again
        a.sync(&mut server);
        server.calls.clear();
        assert_eq!(a.sync(&mut server), Report::default());
        assert_eq!(b.sync(&mut server), Report::default());
        assert_eq!(server.calls.get("list"), Some(&2));
        assert_eq!(server.calls.get("get"), None);
    }

    #[test]
    fn creates_the_server_folder() {
        let mut server = FakeRemote::default();
        let mut a = Device::new();
        a.write("library.json", "{}");
        a.sync(&mut server);
        assert!(server.exists);
        assert_eq!(server.content("library.json"), Some("{}".into()));
    }

    #[test]
    fn passes_changes_on() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("a"));
        a.sync(&mut server);
        b.sync(&mut server);

        b.write("nb/page_1.json", &page("b"));
        assert_eq!(b.sync(&mut server).uploaded, 1);
        assert_eq!(a.sync(&mut server).downloaded, vec!["nb/page_1.json"]);
        assert_eq!(a.read("nb/page_1.json"), Some(page("b")));
    }

    #[test]
    fn keeps_both_versions_of_a_page_changed_on_both_sides() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("a"));
        a.sync(&mut server);
        b.sync(&mut server);

        a.write("nb/page_1.json", &page("from a"));
        b.write("nb/page_1.json", &page("from b"));
        a.sync(&mut server);
        let report = b.sync(&mut server);
        assert_eq!(report.conflicts, 1);
        // Ours stays and goes up, theirs is kept next to it (locally only)
        assert_eq!(b.read("nb/page_1.json"), Some(page("from b")));
        assert_eq!(server.content("nb/page_1.json"), Some(page("from b")));
        let copy = b
            .files()
            .into_iter()
            .find(|f| f.contains("(conflict"))
            .unwrap();
        assert_eq!(b.read(&copy), Some(page("from a")));
        assert_eq!(
            crate::disk_watch::conflict_copy_of(copy.rsplit('/').next().unwrap()),
            Some(1)
        );
        assert!(!server.files.keys().any(|f| f.contains("conflict")));
    }

    /// A real page with strokes at these heights (ids from 1).
    fn page_with(strokes: &[(u64, f32)]) -> String {
        let mut page = crate::document::Page::new(1, crate::document::PageBackground::Blank);
        for &(id, y) in strokes {
            let points = (0..3)
                .map(|i| crate::document::StylusSample {
                    position: glam::Vec2::new(100.0 + 50.0 * i as f32, y),
                    pressure: 0.5,
                    timestamp: 0.0,
                })
                .collect();
            page.add_stroke(crate::document::Stroke::new(
                id,
                points,
                Vec::new(),
                [0.0, 0.0, 0.0, 1.0],
            ));
        }
        serde_json::to_string(&storage::PageData::from(&page)).unwrap()
    }

    fn heights(content: &str) -> Vec<(u64, f32)> {
        let data: storage::PageData = serde_json::from_str(content).unwrap();
        data.strokes
            .iter()
            .map(|s| (s.id, s.samples[0].y))
            .collect()
    }

    #[test]
    fn merges_a_page_written_on_two_devices_stroke_by_stroke() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page_with(&[(1, 10.0), (2, 20.0)]));
        a.sync(&mut server);
        b.sync(&mut server);

        // Both draw a stroke (with the same id), b also erases stroke 1
        a.write(
            "nb/page_1.json",
            &page_with(&[(1, 10.0), (2, 20.0), (3, 30.0)]),
        );
        b.write("nb/page_1.json", &page_with(&[(2, 20.0), (3, 90.0)]));
        a.sync(&mut server);
        let report = b.sync(&mut server);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.merged, 1);
        assert_eq!(report.downloaded, vec!["nb/page_1.json"]);
        assert!(!b.files().iter().any(|f| f.contains("conflict")));
        let merged = heights(&b.read("nb/page_1.json").unwrap());
        assert_eq!(merged, vec![(2, 20.0), (4, 30.0), (3, 90.0)]);

        // a gets the same page, and both stay in step
        a.sync(&mut server);
        assert_eq!(a.read("nb/page_1.json"), b.read("nb/page_1.json"));
        assert_eq!(a.sync(&mut server), Report::default());
        assert_eq!(b.sync(&mut server), Report::default());

        // Only the latest version of each page is kept as common ancestor
        let kept = fs::read_dir(b.dir.path().join(BASE_DIR)).unwrap().count();
        assert_eq!(kept, 1);
    }

    #[test]
    fn keeps_a_conflict_copy_only_once() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("a"));
        a.sync(&mut server);
        b.write("nb/page_1.json", &page("b"));
        // The upload after keeping the copy is refused (changed again meanwhile)
        server.refuse_puts = 1;
        assert_eq!(b.sync(&mut server).deferred, 1);
        b.sync(&mut server);
        let copies = b
            .files()
            .into_iter()
            .filter(|f| f.contains("(conflict"))
            .count();
        assert_eq!(copies, 1);
        assert_eq!(server.content("nb/page_1.json"), Some(page("b")));
    }

    #[test]
    fn an_empty_page_gives_way() {
        let empty = |id: u64| {
            serde_json::to_string(&storage::PageData::from(&crate::document::Page::new(
                id,
                crate::document::PageBackground::Grid5mm,
            )))
            .unwrap()
        };
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("default/page_1.json", &page("written"));
        a.write("default/page_2.json", &empty(2));
        a.sync(&mut server);
        // A new installation with its own empty default notebook
        b.write("default/page_1.json", &empty(1));
        b.write("default/page_2.json", &page("written on b"));
        let report = b.sync(&mut server);
        assert_eq!(report.conflicts, 0);
        assert_eq!(b.read("default/page_1.json"), Some(page("written")));
        assert_eq!(
            server.content("default/page_2.json"),
            Some(page("written on b"))
        );
    }

    #[test]
    fn same_content_on_both_sides_is_no_conflict() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("same"));
        b.write("nb/page_1.json", &page("same"));
        a.sync(&mut server);
        let report = b.sync(&mut server);
        assert_eq!(report.conflicts, 0);
        assert_eq!(report.uploaded, 0);
        assert_eq!(b.sync(&mut server), Report::default());
    }

    #[test]
    fn deletions_travel_but_changes_win() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("1"));
        a.write("nb/page_2.json", &page("2"));
        a.sync(&mut server);
        b.sync(&mut server);

        // Deleted on a: gone on the server, then on b (into its trash)
        a.remove("nb/page_1.json");
        assert_eq!(a.sync(&mut server).deleted_remote, 1);
        assert!(server.content("nb/page_1.json").is_none());
        assert_eq!(b.sync(&mut server).deleted_local, 1);
        assert!(b.read("nb/page_1.json").is_none());
        assert!(b
            .files()
            .iter()
            .any(|f| f.starts_with(".trash/") && f.ends_with("nb/page_1.json")));

        // Deleted on a, changed on b: comes back
        a.remove("nb/page_2.json");
        b.write("nb/page_2.json", &page("2 changed"));
        b.sync(&mut server);
        a.sync(&mut server);
        assert_eq!(a.read("nb/page_2.json"), Some(page("2 changed")));
        assert_eq!(server.content("nb/page_2.json"), Some(page("2 changed")));
    }

    #[test]
    fn deleted_notebooks_go_to_the_trash() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/manifest.json", "{}");
        a.write("nb/page_1.json", &page("1"));
        a.sync(&mut server);
        b.sync(&mut server);

        // The app moves deleted notebooks into .trash
        fs::create_dir_all(a.dir.path().join(".trash")).unwrap();
        fs::rename(a.dir.path().join("nb"), a.dir.path().join(".trash/nb_1")).unwrap();
        assert_eq!(a.sync(&mut server).deleted_remote, 1);
        assert!(!server.dirs.contains("nb"));
        assert!(server.files.is_empty());

        b.write("nb/.lock", "");
        assert_eq!(b.sync(&mut server).deleted_local, 1);
        assert!(!b.dir.path().join("nb").exists());
        assert!(b
            .files()
            .iter()
            .any(|f| f.starts_with(".trash/nb_") && f.ends_with("page_1.json")));
    }

    #[test]
    fn an_open_notebook_deleted_elsewhere_comes_back() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/manifest.json", "{}");
        a.write("nb/page_1.json", &page("1"));
        a.write("other.json", "");
        a.sync(&mut server);
        b.sync(&mut server);
        server.delete("nb", None).unwrap();
        server.set("library.json", "{}");

        b.ctx.open_notebook = Some("nb".into());
        b.sync(&mut server);
        assert_eq!(b.read("nb/page_1.json"), Some(page("1")));
        assert_eq!(server.content("nb/page_1.json"), Some(page("1")));
    }

    #[test]
    fn waits_with_changes_to_an_open_notebook_with_unsaved_changes() {
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/page_1.json", &page("1"));
        a.write("nb2/page_1.json", &page("1"));
        a.sync(&mut server);
        b.sync(&mut server);

        a.write("nb/page_1.json", &page("new"));
        a.write("nb2/page_1.json", &page("new"));
        a.sync(&mut server);
        b.ctx = Context {
            open_notebook: Some("nb".into()),
            busy: true,
            ..Default::default()
        };
        let report = b.sync(&mut server);
        assert_eq!(report.deferred, 1);
        assert_eq!(report.downloaded, vec!["nb2/page_1.json"]);
        assert_eq!(b.read("nb/page_1.json"), Some(page("1")));

        // The folder ETag must not hide the waiting change
        b.ctx.busy = false;
        assert_eq!(b.sync(&mut server).downloaded, vec!["nb/page_1.json"]);
        assert_eq!(b.read("nb/page_1.json"), Some(page("new")));
    }

    #[test]
    fn stops_instead_of_deleting_everything() {
        let mut server = FakeRemote::new();
        let mut a = Device::new();
        a.write("nb/page_1.json", &page("1"));
        a.sync(&mut server);

        // Server folder removed or renamed: nothing is deleted locally
        server.files.clear();
        server.dirs.clear();
        server.exists = false;
        assert!(run_pass(&mut server, a.dir.path(), &mut a.state, &a.ctx).is_err());
        assert_eq!(a.read("nb/page_1.json"), Some(page("1")));

        // A fresh state (after reconnecting) uploads again
        a.state.files.clear();
        a.state.dirs.clear();
        a.sync(&mut server);
        assert_eq!(server.content("nb/page_1.json"), Some(page("1")));

        // Storage folder missing (drive not mounted): nothing is deleted on the server
        let mut b = Device::new();
        b.sync(&mut server);
        let gone = b.dir.path().join("missing");
        let mut state = b.state.clone();
        state
            .files
            .insert("nb/page_1.json".into(), FileState::default());
        assert!(run_pass(&mut server, &gone, &mut state, &b.ctx).is_err());
        assert!(server.content("nb/page_1.json").is_some());
    }

    #[test]
    fn a_first_sync_with_both_sides_filled_deletes_nothing() {
        let mut server = FakeRemote::new();
        server.set("nb/page_1.json", &page("server"));
        let mut a = Device::new();
        a.write("nb/page_2.json", &page("local"));
        a.sync(&mut server);
        assert_eq!(a.read("nb/page_1.json"), Some(page("server")));
        assert_eq!(server.content("nb/page_2.json"), Some(page("local")));
    }

    #[test]
    fn merges_manifests_changed_on_both_sides() {
        let manifest = |pages: &[(u64, &str)], next: u64| {
            let mut m = storage::NotebookManifest::new("nb", "Title");
            m.pages = pages
                .iter()
                .map(|(id, title)| {
                    let mut meta = storage::PageMeta::new(*id, None);
                    meta.title = (!title.is_empty()).then(|| title.to_string());
                    meta
                })
                .collect();
            m.page_ids = pages.iter().map(|(id, _)| *id).collect();
            m.next_page_id = next;
            m.created_at = 1;
            m.modified_at = 1;
            serde_json::to_string(&m).unwrap()
        };
        let mut server = FakeRemote::new();
        let (mut a, mut b) = (Device::new(), Device::new());
        a.write("nb/manifest.json", &manifest(&[(1, ""), (2, "")], 3));
        a.sync(&mut server);
        b.sync(&mut server);

        // a adds page 3 after page 1 and titles page 2; b removes page 1 and adds page 4
        a.write(
            "nb/manifest.json",
            &manifest(&[(1, ""), (3, ""), (2, "Two")], 4),
        );
        b.write("nb/manifest.json", &manifest(&[(2, ""), (4, "")], 5));
        a.sync(&mut server);
        let report = b.sync(&mut server);
        assert_eq!(report.merged, 1);
        let merged: storage::NotebookManifest =
            serde_json::from_str(&b.read("nb/manifest.json").unwrap()).unwrap();
        let pages: Vec<(u64, Option<String>)> = merged
            .pages
            .iter()
            .map(|p| (p.id, p.title.clone()))
            .collect();
        assert_eq!(pages, vec![(3, None), (2, Some("Two".into())), (4, None)]);
        assert_eq!(merged.next_page_id, 5);
        a.sync(&mut server);
        assert_eq!(a.read("nb/manifest.json"), b.read("nb/manifest.json"));
    }

    #[test]
    fn merges_json_lists_and_values() {
        let base = serde_json::json!({"folders": ["A", "B"], "notebooks": {"x": "A"}, "n": 1});
        let ours = serde_json::json!({"folders": ["A", "B", "C"], "notebooks": {"x": "B"}, "n": 2});
        let theirs =
            serde_json::json!({"folders": ["B", "D"], "notebooks": {"x": "A", "y": "D"}, "n": 3});
        assert_eq!(
            merge_json(Some(&base), &ours, &theirs),
            serde_json::json!({"folders": ["B", "D", "C"], "notebooks": {"x": "B", "y": "D"}, "n": 3})
        );
        // Without a common ancestor nothing is removed
        assert_eq!(
            merge_json(None, &serde_json::json!(["A"]), &serde_json::json!(["B"])),
            serde_json::json!(["B", "A"])
        );
    }

    /// Against a real server: `INK_NOTES_NEXTCLOUD_TEST=<file>` with address, login name and app
    /// password on three lines; works in the folder `ink-notes-test` only.
    fn test_account(var: &str) -> Account {
        let file = std::env::var(var).unwrap_or_else(|_| panic!("{var}"));
        let lines: Vec<String> = fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|l| l.trim().to_string())
            .collect();
        let server = nextcloud::normalize_server(&lines[0]).unwrap();
        let client = nextcloud::Client::new(None);
        let user_id = nextcloud::user_id(&client, &server, &lines[1], &lines[2]).unwrap();
        Account {
            server,
            login_name: lines[1].clone(),
            user_id,
            app_password: lines[2].clone(),
            pinned_cert: None,
        }
    }

    /// Sharing a notebook between two accounts on a real server (Issue #69): like
    /// `real_server`, with a second account in `INK_NOTES_NEXTCLOUD_TEST2`.
    /// `cargo test --lib real_server_sharing -- --ignored`
    fn incoming(id: &str, item: &str, permissions: u32) -> nextcloud::Share {
        nextcloud::Share {
            id: id.into(),
            owner: "harald".into(),
            owner_name: "Harald".into(),
            path: "/mathe".into(),
            share_with: "pia".into(),
            share_with_name: "Pia".into(),
            share_type: 0,
            permissions,
            is_folder: true,
            item: item.into(),
        }
    }

    #[test]
    fn a_notebook_shared_twice_with_me_is_there_once() {
        // Shared with my study group (read only) and with me (writable), plus another one
        let shares = vec![
            incoming("test-41", "test-700", 1),
            incoming("test-42", "test-700", 15),
            incoming("test-43", "test-701", 1),
        ];
        let folders = one_share_per_folder(shares);
        assert_eq!(folders.len(), 2);
        let (name, share, ids) = &folders[0];
        assert_eq!(name, "@share-test-700");
        assert!(share.can_write());
        assert_eq!(ids, &["test-41".to_string(), "test-42".to_string()]);
        assert!(!folders[1].1.can_write());
    }

    #[test]
    fn old_share_folders_are_renamed_and_ended_shares_trashed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = |id: &str| ShareMarker {
            share_id: id.into(),
            owner: "harald".into(),
            owner_name: "Harald".into(),
            read_only: false,
        };
        for id in ["test-41", "test-42", "test-50"] {
            let folder = dir.path().join(shared_folder_name(id));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("manifest.json"), b"{}").unwrap();
            storage::atomic_write_json(&folder.join(SHARE_MARKER_FILE), &marker(id)).unwrap();
        }
        let ids = ["test-41".to_string(), "test-42".to_string()];

        let mut changed = false;
        // The open one keeps its old name for now
        let open = Context {
            open_notebook: Some("@share-test-42".into()),
            ..Context::default()
        };
        let name = adopt_old_folder(
            dir.path(),
            "@share-test-700".into(),
            &ids,
            &open,
            &mut changed,
        );
        assert_eq!(name, "@share-test-42");
        assert!(!changed);

        // Closed: the first old folder becomes the new one
        let ctx = Context::default();
        let name = adopt_old_folder(
            dir.path(),
            "@share-test-700".into(),
            &ids,
            &ctx,
            &mut changed,
        );
        assert_eq!(name, "@share-test-700");
        assert!(changed);
        assert!(dir.path().join("@share-test-700/manifest.json").exists());
        assert!(!dir.path().join("@share-test-41").exists());

        // The second copy and the notebook no longer shared go to the trash, my own stays
        fs::create_dir_all(dir.path().join("mine")).unwrap();
        let current = BTreeSet::from(["@share-test-700".to_string()]);
        assert!(drop_ended_shares(dir.path(), &current, &ctx));
        let mut left: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".trash", "@share-test-700", "mine"]);
        assert_eq!(fs::read_dir(dir.path().join(".trash")).unwrap().count(), 2);
    }

    #[test]
    #[ignore]
    fn real_server_sharing() {
        let owner = test_account("INK_NOTES_NEXTCLOUD_TEST");
        let guest = test_account("INK_NOTES_NEXTCLOUD_TEST2");
        let folder = "ink-notes-share-test";
        let mut mine = nextcloud::WebDav::with_folder(&owner, folder).unwrap();
        mine.delete("", None).unwrap();
        mine.mkdir("").unwrap();

        // The owner's notebook, synced as usual
        let mut a = Device::new();
        a.write(
            "mathe/manifest.json",
            r#"{"id":"mathe","title":"Mathe","pages":[{"id":1}],"page_ids":[1]}"#,
        );
        a.write("mathe/page_1.json", &page_with(&[(1, 10.0)]));
        run_pass(&mut mine, a.dir.path(), &mut a.state, &a.ctx).unwrap();
        let share = nextcloud::create_share(&owner, &format!("/{folder}/mathe"), &guest.user_id, 0)
            .unwrap();
        assert!(nextcloud::my_shares(&owner)
            .unwrap()
            .iter()
            .any(|s| s.id == share.id));
        let found = nextcloud::search_sharees(&owner, &guest.user_id[..3]).unwrap();
        assert!(
            found.iter().any(|s| s.share_with == guest.user_id),
            "{found:?}"
        );

        // The guest finds it and syncs it as a notebook of its own
        let theirs = nextcloud::shares_with_me(&guest)
            .unwrap()
            .into_iter()
            .find(|s| s.id == share.id)
            .expect("shared with the guest");
        assert!(theirs.can_write());
        let name = shared_folder_name(&theirs.id);
        let mut b = Device::new();
        b.ctx.only = Some(name.clone());
        let mut mounted = nextcloud::Mounted::new(
            nextcloud::WebDav::with_folder(&guest, &theirs.path).unwrap(),
            &name,
        );
        assert!(mounted.is_notebook().unwrap());
        let mut b_state = SyncState::default();
        run_pass(&mut mounted, b.dir.path(), &mut b_state, &b.ctx).unwrap();
        let page_path = format!("{name}/page_1.json");
        assert_eq!(heights(&b.read(&page_path).unwrap()), vec![(1, 10.0)]);
        // Nothing of the guest's own notebooks goes into the share
        b.write("own/page_1.json", &page_with(&[(1, 5.0)]));

        // Both write at the same time
        a.write("mathe/page_1.json", &page_with(&[(1, 10.0), (2, 20.0)]));
        b.write(&page_path, &page_with(&[(1, 10.0), (2, 90.0)]));
        run_pass(&mut mine, a.dir.path(), &mut a.state, &a.ctx).unwrap();
        let report = run_pass(&mut mounted, b.dir.path(), &mut b_state, &b.ctx).unwrap();
        assert_eq!(report.merged, 1);
        run_pass(&mut mine, a.dir.path(), &mut a.state, &a.ctx).unwrap();
        let merged = heights(&a.read("mathe/page_1.json").unwrap());
        assert_eq!(merged.len(), 3, "{merged:?}");
        assert_eq!(a.read("mathe/page_1.json"), b.read(&page_path));
        assert!(mine.list("own").unwrap().is_none());

        // The guest leaves: the owner keeps the notebook
        fs::remove_dir_all(b.dir.path().join(&name)).unwrap();
        run_pass(&mut mounted, b.dir.path(), &mut b_state, &b.ctx).unwrap();
        assert!(!nextcloud::shares_with_me(&guest)
            .unwrap()
            .iter()
            .any(|s| s.id == share.id));
        assert!(mine.get("mathe/page_1.json").is_ok());

        let _ = nextcloud::delete_share(&owner, &share.id);
        mine.delete("", None).unwrap();
    }

    /// `cargo test --lib real_server -- --ignored`
    #[test]
    #[ignore]
    fn real_server() {
        let file = std::env::var("INK_NOTES_NEXTCLOUD_TEST").expect("INK_NOTES_NEXTCLOUD_TEST");
        let lines: Vec<String> = fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|l| l.trim().to_string())
            .collect();
        let server = nextcloud::normalize_server(&lines[0]).unwrap();
        let client = nextcloud::Client::new(None);
        nextcloud::check_server(&client, &server).unwrap();
        let user_id = nextcloud::user_id(&client, &server, &lines[1], &lines[2]).unwrap();
        let account = Account {
            server,
            login_name: lines[1].clone(),
            user_id,
            app_password: lines[2].clone(),
            pinned_cert: None,
        };
        let mut remote = nextcloud::WebDav::with_folder(&account, "ink-notes-test").unwrap();
        remote.delete("", None).unwrap();

        let sync = |device: &mut Device, remote: &mut nextcloud::WebDav| {
            run_pass(remote, device.dir.path(), &mut device.state, &device.ctx).unwrap()
        };
        let (mut a, mut b) = (Device::new(), Device::new());
        let asset = format!("Mathe ü 1/assets/{}.png", "ab".repeat(32));
        a.write("library.json", r#"{"folders":[],"notebooks":{}}"#);
        a.write("Mathe ü 1/page_1.json", &page("eins"));
        a.write("Mathe ü 1/page_2.json", &page("zwei"));
        a.write(&asset, "png");
        assert_eq!(sync(&mut a, &mut remote).uploaded, 4);
        assert_eq!(sync(&mut b, &mut remote).downloaded.len(), 4);
        assert_eq!(b.read(&asset), Some("png".into()));
        sync(&mut a, &mut remote);
        assert_eq!(sync(&mut a, &mut remote), Report::default());
        assert_eq!(sync(&mut b, &mut remote), Report::default());

        // Change, conflict, deletion
        a.write("Mathe ü 1/page_1.json", &page("eins von a"));
        b.write("Mathe ü 1/page_1.json", &page("eins von b"));
        a.remove("Mathe ü 1/page_2.json");
        sync(&mut a, &mut remote);
        let report = sync(&mut b, &mut remote);
        assert_eq!(report.conflicts, 1);
        assert_eq!(report.deleted_local, 1);
        sync(&mut a, &mut remote);
        assert_eq!(a.read("Mathe ü 1/page_1.json"), Some(page("eins von b")));
        assert!(b.read("Mathe ü 1/page_2.json").is_none());

        // Deleting the notebook
        fs::create_dir_all(a.dir.path().join(".trash")).unwrap();
        fs::rename(
            a.dir.path().join("Mathe ü 1"),
            a.dir.path().join(".trash/m"),
        )
        .unwrap();
        assert_eq!(sync(&mut a, &mut remote).deleted_remote, 1);
        assert_eq!(sync(&mut b, &mut remote).deleted_local, 1);
        assert!(!b.dir.path().join("Mathe ü 1").exists());
        remote.delete("", None).unwrap();
    }

    #[test]
    fn state_belongs_to_one_pair_of_folders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = SyncState::load(&path, Path::new("/a"), "srv");
        state
            .files
            .insert("library.json".into(), FileState::default());
        state.save(&path).unwrap();
        assert_eq!(SyncState::load(&path, Path::new("/a"), "srv"), state);
        assert!(SyncState::load(&path, Path::new("/b"), "srv")
            .files
            .is_empty());
        assert!(SyncState::load(&path, Path::new("/a"), "other")
            .files
            .is_empty());
    }

    #[test]
    fn shared_and_own_passes_keep_separate_sync_bases() {
        let mut own_server = FakeRemote::new();
        let mut share_server = FakeRemote::new();

        // Owner device pushes both notebooks to their servers
        let mut owner = Device::new();
        owner.write("own/page_1.json", &page_with(&[(1, 10.0), (2, 20.0)]));
        owner.sync(&mut own_server);

        let mut share_owner = Device::new();
        share_owner.ctx.only = Some("@share-700".into());
        share_owner.write(
            "@share-700/page_1.json",
            &page_with(&[(1, 10.0), (2, 20.0)]),
        );
        share_owner.sync(&mut share_server);

        // Device B shares one local directory across its own pass (only = None)
        // and an incoming share pass (only = Some("@share-700"))
        let b_dir = tempfile::tempdir().unwrap();
        let mut own_state = SyncState::default();
        let own_ctx = Context::default();
        let mut share_state = SyncState::default();
        let share_ctx = Context {
            only: Some("@share-700".into()),
            ..Context::default()
        };

        run_pass(&mut own_server, b_dir.path(), &mut own_state, &own_ctx).unwrap();
        run_pass(
            &mut share_server,
            b_dir.path(),
            &mut share_state,
            &share_ctx,
        )
        .unwrap();
        // Running the own pass again must not wipe the share's .sync-base and vice versa
        run_pass(&mut own_server, b_dir.path(), &mut own_state, &own_ctx).unwrap();

        // Concurrent edits: owner adds stroke 3, B erases stroke 1 on BOTH notebooks
        owner.write(
            "own/page_1.json",
            &page_with(&[(1, 10.0), (2, 20.0), (3, 30.0)]),
        );
        owner.sync(&mut own_server);
        share_owner.write(
            "@share-700/page_1.json",
            &page_with(&[(1, 10.0), (2, 20.0), (3, 30.0)]),
        );
        share_owner.sync(&mut share_server);

        fs::write(
            b_dir.path().join("own/page_1.json"),
            page_with(&[(2, 20.0)]),
        )
        .unwrap();
        fs::write(
            b_dir.path().join("@share-700/page_1.json"),
            page_with(&[(2, 20.0)]),
        )
        .unwrap();

        let own_report = run_pass(&mut own_server, b_dir.path(), &mut own_state, &own_ctx).unwrap();
        let share_report = run_pass(
            &mut share_server,
            b_dir.path(),
            &mut share_state,
            &share_ctx,
        )
        .unwrap();
        assert_eq!(own_report.merged, 1);
        assert_eq!(share_report.merged, 1);

        // Erasure of stroke 1 must stay erased in both notebooks (only true with 3-way base)
        let own_merged =
            heights(&fs::read_to_string(b_dir.path().join("own/page_1.json")).unwrap());
        let share_merged =
            heights(&fs::read_to_string(b_dir.path().join("@share-700/page_1.json")).unwrap());
        assert_eq!(own_merged, vec![(2, 20.0), (3, 30.0)]);
        assert_eq!(share_merged, vec![(2, 20.0), (3, 30.0)]);
    }

    #[test]
    fn leaving_read_only_or_changed_share_does_not_redownload() {
        let mut server = FakeRemote::new();
        let mut owner = Device::new();
        owner.ctx.only = Some("@share-700".into());
        owner.write("@share-700/manifest.json", "{}");
        owner.write("@share-700/page_1.json", &page_with(&[(1, 10.0)]));
        owner.write("@share-700/page_2.json", &page_with(&[(1, 20.0)]));
        owner.sync(&mut server);

        // Read-only incoming share
        let guest_dir = tempfile::tempdir().unwrap();
        let mut guest_state = SyncState::default();
        let ro_ctx = Context {
            only: Some("@share-700".into()),
            read_only: true,
            ..Context::default()
        };
        run_pass(&mut server, guest_dir.path(), &mut guest_state, &ro_ctx).unwrap();
        assert!(guest_dir.path().join("@share-700/page_1.json").exists());

        // Deleting a single page locally in a read-only share must not delete it on server
        fs::remove_file(guest_dir.path().join("@share-700/page_2.json")).unwrap();
        run_pass(&mut server, guest_dir.path(), &mut guest_state, &ro_ctx).unwrap();
        assert!(server.files.contains_key("@share-700/page_2.json"));

        // Re-sync after restoring page_2, then leave the entire read-only share locally
        // while the owner also changed page_1 on the server
        owner.write(
            "@share-700/page_1.json",
            &page_with(&[(1, 10.0), (2, 30.0)]),
        );
        owner.sync(&mut server);
        fs::remove_dir_all(guest_dir.path().join("@share-700")).unwrap();
        let report = run_pass(&mut server, guest_dir.path(), &mut guest_state, &ro_ctx).unwrap();
        assert_eq!(report.deleted_remote, 1);
        assert!(report.downloaded.is_empty());
        assert!(!guest_dir.path().join("@share-700").exists());
        assert!(guest_state.files.is_empty());
    }
}
