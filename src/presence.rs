//! Who else has a shared notebook open, and on which page (Issue #69).
//!
//! Every device that has a shared notebook open keeps a small file in its folder,
//! `presence_<device>.json`, with the name of its user and the page shown. The sync carries
//! it to the others like any notebook file; it is rewritten when the page changes and every
//! two minutes, and removed when the notebook is closed. Files that weren't rewritten for ten
//! minutes (the app was killed) are ignored.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const PREFIX: &str = "presence_";
/// How often an unchanged presence is written again, so the others know the app still runs.
pub const HEARTBEAT: Duration = Duration::from_secs(120);
/// Presences older than this (seconds) are gone.
const STALE: u64 = 10 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presence {
    /// Name of the user (Nextcloud display name, otherwise the device)
    pub name: String,
    pub device: String,
    /// Id of the page shown
    pub page: u64,
    /// UNIX time of the last write
    pub updated: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `presence_<12 hex digits>.json`.
pub fn is_presence_file(name: &str) -> bool {
    name.strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|key| {
            (1..=64).contains(&key.len()) && key.chars().all(|c| c.is_ascii_hexdigit())
        })
}

/// File name of this device's presence.
pub fn own_file_name() -> String {
    let hash = Sha256::digest(crate::storage::device_name().as_bytes());
    let key: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("{PREFIX}{key}.json")
}

/// The others who have the notebook in `dir` open, by name.
pub fn read_others(dir: &Path) -> Vec<Presence> {
    let own = own_file_name();
    let now = unix_now();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Presence> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !is_presence_file(&name) || name == own {
                return None;
            }
            let presence: Presence = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
            (presence.updated + STALE >= now).then_some(presence)
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.device.cmp(&b.device)));
    out
}

/// Keeps this device's presence file up to date.
#[derive(Debug, Default)]
pub struct PresenceWriter {
    /// Folder, page, name and time of the last write
    written: Option<(PathBuf, u64, String, Instant)>,
}

impl PresenceWriter {
    /// Writes the presence for the notebook in `dir` showing `page` when something changed
    /// or the last write is old; `shared == false` removes it. Returns whether a file
    /// changed (then the sync should run soon).
    pub fn update(&mut self, dir: &Path, page: u64, name: &str, shared: bool) -> bool {
        if !shared {
            return self.leave();
        }
        let mut changed = false;
        if let Some((old_dir, old_page, old_name, at)) = &self.written {
            // The name changes once the Nextcloud display name is known
            if old_dir == dir && *old_page == page && old_name == name && at.elapsed() < HEARTBEAT {
                return false;
            }
            if old_dir != dir {
                changed |= self.leave();
            }
        }
        let presence = Presence {
            name: name.to_string(),
            device: crate::storage::device_name(),
            page,
            updated: unix_now(),
        };
        if crate::storage::atomic_write_json(&dir.join(own_file_name()), &presence).is_ok() {
            changed = true;
        }
        // Also on failure: don't try again on every frame
        self.written = Some((dir.to_path_buf(), page, name.to_string(), Instant::now()));
        changed
    }

    /// Removes the presence (notebook closed or no longer shared).
    pub fn leave(&mut self) -> bool {
        match self.written.take() {
            Some((dir, ..)) => fs::remove_file(dir.join(own_file_name())).is_ok(),
            None => false,
        }
    }
}

impl Drop for PresenceWriter {
    fn drop(&mut self) {
        self.leave();
    }
}

/// A color per name, the same on every device.
pub fn color_of(name: &str) -> [u8; 3] {
    const COLORS: [[u8; 3]; 6] = [
        [231, 76, 60],
        [46, 134, 222],
        [39, 174, 96],
        [155, 89, 182],
        [230, 126, 34],
        [22, 160, 133],
    ];
    let hash = Sha256::digest(name.as_bytes());
    COLORS[hash[0] as usize % COLORS.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_presence_files_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_presence_file(&own_file_name()));
        assert!(!is_presence_file("presence_.json"));
        assert!(!is_presence_file("page_1.json"));

        // Someone else is on page 3, another one left long ago
        let other = Presence {
            name: "Pia".into(),
            device: "tablet".into(),
            page: 3,
            updated: unix_now(),
        };
        let gone = Presence {
            name: "Tom".into(),
            device: "laptop".into(),
            page: 1,
            updated: unix_now() - 3600,
        };
        fs::write(
            dir.path().join("presence_aaaa.json"),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.path().join("presence_bbbb.json"),
            serde_json::to_vec(&gone).unwrap(),
        )
        .unwrap();

        let mut writer = PresenceWriter::default();
        assert!(writer.update(dir.path(), 1, "Harald", true));
        // Unchanged: nothing to write
        assert!(!writer.update(dir.path(), 1, "Harald", true));
        assert!(writer.update(dir.path(), 2, "Harald", true));
        // Once the display name is known, the others see it right away
        assert!(writer.update(dir.path(), 2, "Harald P.", true));
        assert!(!writer.update(dir.path(), 2, "Harald P.", true));
        let own: Presence =
            serde_json::from_slice(&fs::read(dir.path().join(own_file_name())).unwrap()).unwrap();
        assert_eq!(own.page, 2);
        // Our own file isn't one of the others
        assert_eq!(read_others(dir.path()), vec![other]);

        // Another notebook: the presence moves along
        let second = tempfile::tempdir().unwrap();
        assert!(writer.update(second.path(), 5, "Harald", true));
        assert!(!dir.path().join(own_file_name()).exists());
        assert!(writer.update(second.path(), 5, "Harald", false));
        assert!(!second.path().join(own_file_name()).exists());
        assert!(!writer.update(second.path(), 5, "Harald", false));
    }
}
