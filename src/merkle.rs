//! Fingerprints and diagnostics for the sorted, deduplicated regular files
//! returned by Repository::select. No working-tree content is consulted.

use crate::{Blob, wire::mix};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

fn directory() -> Sha256 {
    Sha256::new_with_prefix(b"zipci:directory:v1\0")
}

// Fold completed directories into their parent. Directory records hold
// fixed-size digests, while file records hold framed Git object IDs so
// SHA-1 and SHA-256 repositories both have an unambiguous representation.
fn close_to(depth: usize, parents: &mut Vec<(&str, Sha256)>, current: &mut Sha256) {
    while parents.len() > depth {
        let (name, parent) = parents.pop().unwrap();
        let digest = std::mem::replace(current, parent).finalize();
        current.update(b"D");
        mix(current, name.as_bytes());
        current.update(digest);
    }
}

/// A single pass in full-path byte order. Each subtree is contiguous, so
/// only the hashers for the current directory and its ancestors are live.
pub(crate) fn root(blobs: &[&Blob]) -> String {
    let mut parents: Vec<(&str, Sha256)> = Vec::new();
    let mut current = directory();
    for blob in blobs {
        let mut path = blob.entry.path.split('/');
        let file = path.next_back().unwrap();
        let mut dirs = path.peekable();
        let common = parents
            .iter()
            .take_while(|(name, _)| dirs.next_if_eq(name).is_some())
            .count();
        close_to(common, &mut parents, &mut current);
        for name in dirs {
            parents.push((name, current));
            current = directory();
        }
        current.update(b"F");
        mix(&mut current, file.as_bytes());
        mix(&mut current, blob.oid.as_bytes());
        current.update([u8::from(blob.entry.executable)]);
    }
    close_to(0, &mut parents, &mut current);
    format!("{:x}", current.finalize())
}

/// Merge in linear time. A rename is a removal and an addition since guest
/// paths are observable, even when both names refer to the same Git blob.
pub(crate) fn changes(mut before: &[&Blob], mut after: &[&Blob]) -> Value {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut removed = Vec::new();
    while let (Some((old, left)), Some((new, right))) = (before.split_first(), after.split_first())
    {
        match old.entry.path.cmp(&new.entry.path) {
            Ordering::Less => {
                removed.push(&old.entry.path);
                before = left;
            }
            Ordering::Greater => {
                added.push(&new.entry.path);
                after = right;
            }
            Ordering::Equal => {
                if old.oid != new.oid || old.entry.executable != new.entry.executable {
                    modified.push(&new.entry.path);
                }
                before = left;
                after = right;
            }
        }
    }
    added.extend(after.iter().map(|b| &b.entry.path));
    removed.extend(before.iter().map(|b| &b.entry.path));
    json!({"added": added, "modified": modified, "removed": removed})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Entry;

    fn blob(path: &str, oid: &str, executable: bool) -> Blob {
        Blob {
            entry: Entry {
                path: path.into(),
                executable,
                size: 10,
            },
            oid: oid.into(),
            kind: "file".into(),
        }
    }

    #[test]
    fn canonical_directory_vectors() {
        assert_eq!(
            root(&[]),
            "a024b159b2a443b7f0b4a6309c24d1bd984caaac9e0852cfe0d785abc47b6e13"
        );
        let inputs = [
            &blob("a-b", "1", false),
            &blob("a/b", "2", true),
            &blob("a/lib/c", "3", false),
            &blob("aa", "4", false),
        ];
        assert_eq!(
            root(&inputs),
            "0e5762bd92063dbed9419f0e879252f2c4eea6ad0389eee543bae024fb68a81e"
        );
    }

    #[test]
    fn names_modes_and_content_change_the_hash() {
        let a = blob("lib/a", "abc", false);
        for b in [
            blob("lib/a", "abc", true),
            blob("lib/a", "def", false),
            blob("bin/a", "abc", false),
            blob("lib/aa", "bc", false),
            blob("liba", "abc", false),
        ] {
            assert_ne!(root(&[&a]), root(&[&b]));
        }
    }

    #[test]
    fn sorted_diagnostics_cover_mode_edits_and_renames() {
        let a = blob("a", "1", false);
        let b = blob("b", "2", false);
        let c = blob("c", "3", false);
        let d = blob("d", "4", false);
        let before = [&a, &b, &c, &d];
        let after = [
            &blob("b", "2", true),
            &blob("c", "5", false),
            &blob("cc/d", "4", false),
            &blob("z", "1", false),
        ];
        assert_eq!(
            changes(&before, &after),
            json!({
                "added":["cc/d","z"], "modified":["b","c"], "removed":["a","d"]
            })
        );
        assert_eq!(
            changes(&before, &before),
            json!({"added":[],"modified":[],"removed":[]})
        );
        assert_eq!(
            changes(&before, &[])["removed"],
            json!(["a", "b", "c", "d"])
        );
        assert_eq!(
            changes(&[], &after)["added"],
            json!(["b", "c", "cc/d", "z"])
        );
    }
}
