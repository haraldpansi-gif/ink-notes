//! Merging two versions of a page object by object (Issue #69).
//!
//! When the same page was changed on two devices, both versions are combined instead of
//! keeping one of them as a conflict copy: strokes, text boxes, images and comments are
//! compared by their id against the common ancestor (the version both started from):
//! - added on one side: taken over, after the object it followed there (so the order from
//!   bottom to top stays as it was drawn)
//! - removed on one side and unchanged on the other: removed
//! - changed on one side: the changed one; changed on both sides: ours
//! - removed on one side and changed on the other: the changed one stays
//!
//! Both devices hand out stroke ids from the same counter, so two strokes drawn at the same
//! time often get the same id. An id that both sides added with different content is such a
//! collision: ours keeps the id, theirs gets a new one above all ids on the page. The app
//! raises its counter past the ids of every page it loads, so the new id stays unique.
//!
//! Page fields (title, background, size, …) are merged like the manifest
//! ([`crate::cloud_sync::merge_json`]). Without a common ancestor nothing counts as removed:
//! both versions are combined.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::storage::{
    PageData, COMMENTS_FORMAT_VERSION, CURRENT_FORMAT_VERSION, SUPPORTED_FORMAT_VERSION,
};

/// Lists of objects that are merged by id; every other field is merged as a whole.
const LISTS: [&str; 2] = ["strokes", "comments"];

/// Three-way merge of two page files; `None` if one can't be read, comes from a newer app
/// version or the result is no valid page (then keep a conflict copy instead).
pub fn merge_page(base: Option<&[u8]>, ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let ours: Value = serde_json::from_slice(ours).ok()?;
    let theirs: Value = serde_json::from_slice(theirs).ok()?;
    let base: Option<Value> = base
        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        .filter(Value::is_object);
    let too_new = |v: &Value| {
        v.get("format_version")
            .and_then(Value::as_u64)
            .is_some_and(|version| version > u64::from(SUPPORTED_FORMAT_VERSION))
    };
    let is_page = |v: &Value| serde_json::from_value::<PageData>(v.clone()).is_ok();
    if too_new(&ours) || too_new(&theirs) || !is_page(&ours) || !is_page(&theirs) {
        return None;
    }
    if base.as_ref().is_some_and(too_new) {
        return None;
    }

    let fields = |v: &Value| {
        let mut v = v.clone();
        if let Some(map) = v.as_object_mut() {
            for list in LISTS {
                map.remove(list);
            }
        }
        v
    };
    let mut merged = crate::cloud_sync::merge_json(
        base.as_ref().map(fields).as_ref(),
        &fields(&ours),
        &fields(&theirs),
    );
    let map = merged.as_object_mut()?;
    for list in LISTS {
        let items = |v: Option<&Value>| -> Option<Vec<Value>> {
            match v.and_then(|v| v.get(list)) {
                None | Some(Value::Null) => Some(Vec::new()),
                Some(Value::Array(items)) => Some(items.clone()),
                Some(_) => None,
            }
        };
        let o = items(Some(&ours))?;
        let t = items(Some(&theirs))?;
        let b = items(base.as_ref())?;
        let present = |v: &Value| v.get(list).is_some();
        if !present(&ours) && !present(&theirs) {
            continue;
        }
        let out = merge_objects(&b, &o, &t)?;
        if !out.is_empty() || list == "strokes" {
            map.insert(list.to_string(), Value::Array(out));
        } else {
            map.remove(list);
        }
    }
    let has_comments = map
        .get("comments")
        .and_then(Value::as_array)
        .is_some_and(|c| !c.is_empty());
    let ver = map
        .get("format_version")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if has_comments && ver < u64::from(COMMENTS_FORMAT_VERSION) {
        map.insert(
            "format_version".to_string(),
            Value::from(COMMENTS_FORMAT_VERSION),
        );
    } else if !has_comments && ver == u64::from(COMMENTS_FORMAT_VERSION) {
        map.insert(
            "format_version".to_string(),
            Value::from(CURRENT_FORMAT_VERSION),
        );
    }
    let data: PageData = serde_json::from_value(merged.clone()).ok()?;
    if data
        .strokes
        .iter()
        .map(|s| s.id)
        .collect::<HashSet<_>>()
        .len()
        != data.strokes.len()
    {
        return None;
    }
    serde_json::to_vec(&merged).ok()
}

fn id_of(v: &Value) -> Option<u64> {
    v.get("id").and_then(Value::as_u64)
}

/// Merges lists of objects with an `id`, each object taken as a whole; `None` if an object
/// has no id.
fn merge_objects(base: &[Value], ours: &[Value], theirs: &[Value]) -> Option<Vec<Value>> {
    // Objects that can't be told apart by their id can't be merged
    let index = |list: &[Value]| -> Option<HashMap<u64, Value>> {
        let map: HashMap<u64, Value> = list
            .iter()
            .map(|v| Some((id_of(v)?, v.clone())))
            .collect::<Option<_>>()?;
        (map.len() == list.len()).then_some(map)
    };
    let b = index(base)?;
    let o = index(ours)?;
    let t = index(theirs)?;
    let mut next_id = b
        .keys()
        .chain(o.keys())
        .chain(t.keys())
        .max()
        .map_or(1, |max| max + 1);

    let mut out: Vec<Value> = Vec::new();
    // Their objects that were added with an id we use for something else
    let mut collided: HashSet<u64> = HashSet::new();
    for item in ours {
        let id = id_of(item)?;
        match (t.get(&id), b.get(&id)) {
            (Some(theirs), _) if theirs == item => out.push(item.clone()),
            // Changed only by them
            (Some(theirs), Some(base)) if base == item => out.push(theirs.clone()),
            // Changed only by us, or by both: ours
            (Some(_), Some(_)) => out.push(item.clone()),
            // Both added something under the same id
            (Some(_), None) => {
                collided.insert(id);
                out.push(item.clone());
            }
            // Removed by them and unchanged here
            (None, Some(base)) if base == item => {}
            (None, _) => out.push(item.clone()),
        }
    }
    // Where their objects are in `out`, to put what they added after its predecessor
    let mut last: Option<usize> = None;
    for item in theirs {
        let id = id_of(item)?;
        let in_ours = o.contains_key(&id);
        if in_ours && !collided.contains(&id) {
            last = out.iter().position(|v| id_of(v) == Some(id)).or(last);
            continue;
        }
        let item = if collided.contains(&id) {
            // Already taken over under a new id by an earlier merge
            if out.iter().any(|v| same_but_id(v, item)) {
                continue;
            }
            let mut item = item.clone();
            item["id"] = Value::from(next_id);
            next_id += 1;
            item
        } else {
            match b.get(&id) {
                // Removed by us and unchanged there
                Some(base) if base == item => continue,
                _ => item.clone(),
            }
        };
        let at = last.map_or(0, |pos| pos + 1);
        out.insert(at, item);
        last = Some(at);
    }
    Some(out)
}

fn same_but_id(a: &Value, b: &Value) -> bool {
    match (a.as_object(), b.as_object()) {
        (Some(a), Some(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| k == "id" || b.get(k) == Some(v))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stroke(id: u64, x: f32) -> Value {
        json!({ "id": id, "color": [0.0, 0.0, 0.0, 1.0],
                "samples": [{ "x": x, "y": 10.0, "p": 0.5, "t": 0.0 },
                            { "x": x + 5.0, "y": 20.0, "p": 0.5, "t": 0.1 }],
                "tool": "pen", "width": 5.0, "finalized": true })
    }

    fn page(strokes: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "format_version": 9, "id": 3, "background": "Blank", "strokes": strokes
        }))
        .unwrap()
    }

    /// Ids and x positions of the merged strokes, bottom to top.
    fn strokes_of(bytes: &[u8]) -> Vec<(u64, f32)> {
        let data: PageData = serde_json::from_slice(bytes).unwrap();
        data.strokes
            .iter()
            .map(|s| (s.id, s.samples[0].x))
            .collect()
    }

    #[test]
    fn test_strokes_added_on_both_sides_are_all_kept() {
        let base = page(vec![stroke(1, 0.0), stroke(2, 100.0)]);
        let ours = page(vec![stroke(1, 0.0), stroke(2, 100.0), stroke(3, 300.0)]);
        let theirs = page(vec![
            stroke(1, 0.0),
            stroke(2, 100.0),
            stroke(4, 400.0),
            stroke(5, 500.0),
        ]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        assert_eq!(
            strokes_of(&merged),
            vec![(1, 0.0), (2, 100.0), (4, 400.0), (5, 500.0), (3, 300.0)]
        );
    }

    #[test]
    fn test_same_id_drawn_on_two_devices_gets_a_new_id() {
        // Both devices had 2 strokes and handed out id 3 next
        let base = page(vec![stroke(1, 0.0), stroke(2, 100.0)]);
        let ours = page(vec![stroke(1, 0.0), stroke(2, 100.0), stroke(3, 300.0)]);
        let theirs = page(vec![
            stroke(1, 0.0),
            stroke(2, 100.0),
            stroke(3, 700.0),
            stroke(4, 800.0),
        ]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        let strokes = strokes_of(&merged);
        assert_eq!(strokes.len(), 5, "{strokes:?}");
        assert!(strokes.contains(&(3, 300.0)), "ours keeps its id");
        assert!(strokes.contains(&(4, 800.0)));
        let moved = strokes.iter().find(|s| s.1 == 700.0).unwrap();
        assert!(moved.0 > 4, "theirs gets a free id: {strokes:?}");
        // Merging the result again changes nothing more
        let again = merge_page(Some(&base), &merged, &theirs).unwrap();
        assert_eq!(strokes_of(&again), strokes);
        // The other device, which still has its own version, takes it over as it is
        let there = merge_page(Some(&theirs), &theirs, &merged).unwrap();
        let mut there = strokes_of(&there);
        let mut expected = strokes.clone();
        there.sort_by_key(|s| s.0);
        expected.sort_by_key(|s| s.0);
        assert_eq!(there, expected);
    }

    #[test]
    fn test_erased_on_one_side_stays_erased() {
        let base = page(vec![stroke(1, 0.0), stroke(2, 100.0), stroke(3, 200.0)]);
        let ours = page(vec![stroke(1, 0.0), stroke(3, 200.0)]);
        let theirs = page(vec![
            stroke(1, 0.0),
            stroke(2, 100.0),
            stroke(3, 200.0),
            stroke(4, 400.0),
        ]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        assert_eq!(strokes_of(&merged), vec![(1, 0.0), (3, 200.0), (4, 400.0)]);
        // The same the other way round
        let merged = merge_page(Some(&base), &theirs, &ours).unwrap();
        assert_eq!(strokes_of(&merged), vec![(1, 0.0), (3, 200.0), (4, 400.0)]);
    }

    #[test]
    fn test_moved_on_one_side_erased_on_the_other_stays() {
        let base = page(vec![stroke(1, 0.0), stroke(2, 100.0)]);
        let ours = page(vec![stroke(1, 0.0)]);
        let theirs = page(vec![stroke(1, 0.0), stroke(2, 150.0)]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        assert_eq!(strokes_of(&merged), vec![(1, 0.0), (2, 150.0)]);
    }

    #[test]
    fn test_moved_on_both_sides_keeps_ours() {
        let base = page(vec![stroke(1, 0.0)]);
        let ours = page(vec![stroke(1, 50.0)]);
        let theirs = page(vec![stroke(1, 70.0)]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        assert_eq!(strokes_of(&merged), vec![(1, 50.0)]);
        let theirs_only = merge_page(Some(&base), &page(vec![stroke(1, 0.0)]), &theirs).unwrap();
        assert_eq!(strokes_of(&theirs_only), vec![(1, 70.0)]);
    }

    #[test]
    fn test_without_a_common_version_both_are_combined() {
        let ours = page(vec![stroke(1, 0.0), stroke(2, 100.0)]);
        let theirs = page(vec![stroke(1, 0.0), stroke(2, 900.0)]);
        let merged = merge_page(None, &ours, &theirs).unwrap();
        let strokes = strokes_of(&merged);
        assert_eq!(strokes.len(), 3, "{strokes:?}");
        assert!(strokes.contains(&(1, 0.0)) && strokes.contains(&(2, 100.0)));
    }

    #[test]
    fn test_page_fields_are_merged_too() {
        let base = page(vec![stroke(1, 0.0)]);
        let mut ours: Value = serde_json::from_slice(&base).unwrap();
        ours["title"] = json!("Analysis");
        let mut theirs: Value = serde_json::from_slice(&base).unwrap();
        theirs["background"] = json!("Grid5mm");
        theirs["strokes"] = json!([stroke(1, 0.0), stroke(2, 10.0)]);
        let merged = merge_page(
            Some(&base),
            &serde_json::to_vec(&ours).unwrap(),
            &serde_json::to_vec(&theirs).unwrap(),
        )
        .unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        assert_eq!(data.title.as_deref(), Some("Analysis"));
        assert_eq!(data.background, crate::document::PageBackground::Grid5mm);
        assert_eq!(data.strokes.len(), 2);
    }

    #[test]
    fn test_unknown_fields_of_strokes_survive() {
        let mut newer = stroke(2, 10.0);
        newer["future_field"] = json!(42);
        let base = page(vec![stroke(1, 0.0)]);
        let theirs = page(vec![stroke(1, 0.0), newer.clone()]);
        let merged = merge_page(Some(&base), &base, &theirs).unwrap();
        let merged: Value = serde_json::from_slice(&merged).unwrap();
        assert_eq!(merged["strokes"][1], newer);
    }

    #[test]
    fn test_comments_are_merged_like_strokes() {
        let comment = |id: u64, text: &str, done: bool| {
            json!({ "id": id, "author": "Pia", "created": 1, "x": 1.0, "y": 2.0,
                    "text": text, "done": done })
        };
        let with = |comments: Vec<Value>| {
            let mut page: Value = serde_json::from_slice(&page(vec![stroke(1, 0.0)])).unwrap();
            if !comments.is_empty() {
                page["format_version"] = json!(10);
                page["comments"] = Value::Array(comments);
            }
            serde_json::to_vec(&page).unwrap()
        };
        let base = with(vec![comment(7, "a", false)]);
        // Marked done here, a new one there
        let ours = with(vec![comment(7, "a", true)]);
        let theirs = with(vec![comment(7, "a", false), comment(9, "b", false)]);
        let merged = merge_page(Some(&base), &ours, &theirs).unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        let comments: Vec<(u64, bool)> = data.comments.iter().map(|c| (c.id, c.done)).collect();
        assert_eq!(comments, vec![(7, true), (9, false)]);
        assert_eq!(data.format_version, 10);
        // Deleted on one side
        let merged = merge_page(Some(&base), &with(vec![]), &base).unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        assert!(data.comments.is_empty());
        assert_eq!(data.format_version, CURRENT_FORMAT_VERSION);

        // Ours removed the last comment (v9), theirs added a new one (v10) -> result must be v10
        let merged = merge_page(
            Some(&base),
            &with(vec![]),
            &with(vec![comment(7, "a", false), comment(9, "b", false)]),
        )
        .unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        assert_eq!(data.comments.len(), 1);
        assert_eq!(data.comments[0].id, 9);
        assert_eq!(data.format_version, COMMENTS_FORMAT_VERSION);

        // Without common ancestor: ours v9, theirs v10 -> result must be v10
        let merged = merge_page(None, &with(vec![]), &with(vec![comment(9, "b", false)])).unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        assert_eq!(data.comments.len(), 1);
        assert_eq!(data.format_version, COMMENTS_FORMAT_VERSION);

        // All comments removed across both sides -> format_version drops back to CURRENT_FORMAT_VERSION (9)
        let base_two = with(vec![comment(7, "a", false), comment(9, "b", false)]);
        let merged = merge_page(
            Some(&base_two),
            &with(vec![comment(9, "b", false)]),
            &with(vec![comment(7, "a", false)]),
        )
        .unwrap();
        let data: PageData = serde_json::from_slice(&merged).unwrap();
        assert!(data.comments.is_empty());
        assert_eq!(data.format_version, CURRENT_FORMAT_VERSION);
    }

    #[test]
    fn test_pages_of_a_newer_version_are_not_merged() {
        let base = page(vec![stroke(1, 0.0)]);
        let mut theirs: Value = serde_json::from_slice(&base).unwrap();
        theirs["format_version"] = json!(SUPPORTED_FORMAT_VERSION + 1);
        let theirs = serde_json::to_vec(&theirs).unwrap();
        assert!(merge_page(Some(&base), &base, &theirs).is_none());
        assert!(merge_page(Some(&base), &base, b"{not json").is_none());
    }
}
