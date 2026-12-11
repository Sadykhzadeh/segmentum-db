//! Ranges, prefixes and counts over keys of every width: multi-byte
//! characters, keys at the 256-byte limit, and the characters at the edges of
//! the code point order, against a `BTreeMap`, with bounds that are keys, parts
//! of keys, and keys with a character added.

mod common;

use std::collections::BTreeMap;
use std::ops::Bound;

use bson::doc;
use common::Rng;
use segmentum::{Database, MAX_ID_LENGTH, WriteBatch};
use tempfile::tempdir;

/// Characters of one, two, three and four bytes, and the ones on either side
/// of the surrogate gap and at the end of the code space.
const PIECES: [&str; 11] = [
    "a",
    "b",
    "/",
    "\u{e9}",
    "\u{4e2d}",
    "\u{d7ff}",
    "\u{e000}",
    "\u{fffd}",
    "\u{1f600}",
    "\u{10ffff}",
    "\u{0}",
];

fn random_key(rng: &mut Rng) -> String {
    let mut key = String::new();
    for _ in 0..1 + rng.below(5) {
        key.push_str(PIECES[rng.below(PIECES.len() as u64) as usize]);
    }
    key
}

/// A key of exactly `MAX_ID_LENGTH` bytes that starts with `head` and has
/// multi-byte characters in it, padded with ASCII to land on the limit.
fn key_at_the_limit(head: &str, rng: &mut Rng) -> String {
    let mut key = head.to_string();
    while key.len() + 4 <= MAX_ID_LENGTH - 4 {
        key.push_str(PIECES[3 + rng.below(7) as usize]);
    }
    while key.len() < MAX_ID_LENGTH {
        key.push('z');
    }
    assert_eq!(key.len(), MAX_ID_LENGTH);
    key
}

/// Every boundary of a character in `key`, as a prefix.
fn prefixes(key: &str) -> Vec<&str> {
    key.char_indices()
        .map(|(i, _)| &key[..i])
        .chain([key])
        .collect()
}

fn as_ref(bound: &Bound<String>) -> Bound<&str> {
    match bound {
        Bound::Included(s) => Bound::Included(s.as_str()),
        Bound::Excluded(s) => Bound::Excluded(s.as_str()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn within(key: &str, low: Bound<&str>, high: Bound<&str>) -> bool {
    (match low {
        Bound::Included(l) => key >= l,
        Bound::Excluded(l) => key > l,
        Bound::Unbounded => true,
    }) && (match high {
        Bound::Included(h) => key <= h,
        Bound::Excluded(h) => key < h,
        Bound::Unbounded => true,
    })
}

fn read(scan: impl Iterator<Item = segmentum::Result<(String, bson::Document)>>) -> Vec<String> {
    scan.map(|item| {
        let (id, doc) = item.unwrap();
        assert_eq!(doc.get_i32("len").unwrap() as usize, id.len());
        id
    })
    .collect()
}

#[test]
fn ranges_prefixes_and_counts_match_a_map_for_every_kind_of_key() {
    let mut rng = Rng::new(0xC0FFEE);
    let mut keys: Vec<String> = (0..400).map(|_| random_key(&mut rng)).collect();
    for head in ["", "a", "\u{4e2d}", "\u{10ffff}", "z/"] {
        keys.push(key_at_the_limit(head, &mut rng));
        keys.push(key_at_the_limit(head, &mut rng));
    }
    // The longest key and a neighbour that differs only in its last byte.
    let mut near = keys[keys.len() - 1].clone();
    near.pop();
    near.push('y');
    keys.push(near);
    keys.retain(|k| !k.is_empty());

    let dir = tempdir().unwrap();
    let db = Database::open(dir.path().join("keys.sdb")).unwrap();
    db.set_sync_on_write(false);
    let mut model = BTreeMap::new();
    let mut batch = WriteBatch::new();
    for key in &keys {
        batch
            .put(doc! { "_id": key.as_str(), "len": key.len() as i32 })
            .unwrap();
        model.insert(key.clone(), key.len() as i32);
    }
    db.commit(batch).unwrap();
    assert_eq!(db.count(), model.len());
    assert!(model.keys().any(|k| k.len() == MAX_ID_LENGTH));

    // Bounds: keys, every prefix of some keys, and keys with a piece added.
    let mut points: Vec<String> = vec![String::new()];
    for key in keys.iter().step_by(7) {
        points.extend(prefixes(key).into_iter().map(str::to_string));
        for piece in ["\u{0}", "a", "\u{10ffff}"] {
            points.push(format!("{key}{piece}"));
        }
    }
    points.sort();
    points.dedup();

    for prefix in &points {
        let want: Vec<String> = model
            .keys()
            .filter(|k| k.starts_with(prefix.as_str()))
            .cloned()
            .collect();
        assert_eq!(read(db.scan_prefix(prefix)), want, "prefix {prefix:?}");
        assert_eq!(db.ids_with_prefix(prefix), want, "ids of prefix {prefix:?}");
        assert_eq!(db.count_prefix(prefix), want.len(), "count of {prefix:?}");
        let n = want.len().min(3);
        assert_eq!(
            read(db.scan_prefix_last(prefix, 3)),
            want[want.len() - n..],
            "last of prefix {prefix:?}"
        );
    }

    for _ in 0..600 {
        let a = &points[rng.below(points.len() as u64) as usize];
        let b = &points[rng.below(points.len() as u64) as usize];
        let pick = |rng: &mut Rng, s: &'_ str| match rng.below(3) {
            0 => Bound::Included(s.to_string()),
            1 => Bound::Excluded(s.to_string()),
            _ => Bound::Unbounded,
        };
        let (low, high) = (pick(&mut rng, a), pick(&mut rng, b));
        let (l, h) = (as_ref(&low), as_ref(&high));
        let want: Vec<String> = model.keys().filter(|k| within(k, l, h)).cloned().collect();
        assert_eq!(read(db.range((l, h))), want, "range {l:?} {h:?}");
        let mut back = read(db.range((l, h)).rev());
        back.reverse();
        assert_eq!(back, want, "reversed range {l:?} {h:?}");
        let n = want.len().min(4);
        assert_eq!(
            read(db.range_last((l, h), 4)),
            want[want.len() - n..],
            "last of range {l:?} {h:?}"
        );
    }

    // `delete_range` takes the same keys out that `range` showed.
    let (l, h) = (Bound::Included("a"), Bound::Excluded("\u{4e2d}"));
    let want: Vec<String> = model.keys().filter(|k| within(k, l, h)).cloned().collect();
    assert!(!want.is_empty());
    assert_eq!(db.delete_range((l, h)).unwrap(), want.len());
    for key in &want {
        model.remove(key);
    }
    assert_eq!(db.ids(), model.keys().cloned().collect::<Vec<_>>());
}
