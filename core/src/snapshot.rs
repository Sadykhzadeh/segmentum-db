//! The index snapshot: a side file (`<name>.index`) that holds the index as of a
//! known offset of the log, so that open can skip walking the part of the log
//! the snapshot covers. FORMAT.md specifies the bytes; this module is the only
//! code that knows them.
//!
//! A snapshot is a cache and never a source of truth: every way in which it
//! can be wrong (absent, torn, damaged, for another file, for another state of
//! this file) must end in "ignored", and the full walk of the log gives the
//! answer. That is why decoding refuses anything it cannot check.

use std::path::{Path, PathBuf};

use crate::crc::crc32c;

use crate::format::{FRAME_OVERHEAD, HEADER_SIZE, put_op_len};
use crate::index::{Index, IndexEntry};
use crate::{MAX_DOCUMENT_SIZE, MAX_ID_LENGTH};

/// File signature: the first byte has the high bit set, then `SEX`, CR LF,
/// 0x1A and a zero byte, for the reasons the log's signature has them.
pub const SIGNATURE: [u8; 8] = [0x89, b'S', b'E', b'X', 0x0D, 0x0A, 0x1A, 0x00];

pub const VERSION: u32 = 1;

/// Bytes of the fixed header, its own checksum included.
pub const HEADER_LEN: usize = 56;

/// Bytes of the checksum at the end of the file.
const TRAILER_LEN: usize = 4;

/// Bytes of an entry besides its key: key length, offset and document size.
const ENTRY_OVERHEAD: usize = 2 + 8 + 4;

/// The end of the log a snapshot covers, and the proof that it is this log:
/// the last frame before that end (or the header, for an empty log) and its
/// checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tail {
    /// Offset of the last frame covered; 0 when the log has no frame yet and
    /// the header is the last thing covered.
    pub frame_start: u64,
    /// The last four bytes before the covered end: the trailer CRC of that
    /// frame, or the header CRC for an empty log.
    pub anchor: u32,
}

/// A decoded snapshot. Everything in it is internally consistent; whether it
/// describes the log that is on disk is for the caller to check.
pub struct Snapshot {
    pub id: u64,
    /// End of the covered part of the log.
    pub covered: u64,
    pub tail: Tail,
    pub index: Index,
    /// Length of the file it was decoded from.
    pub file_len: u64,
}

/// The snapshot file of a database file: its name with `.index` appended.
pub fn path_of(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".index");
    db_path.with_file_name(name)
}

/// The temporary file a snapshot is written to before it is renamed into place.
pub fn temp_path_of(db_path: &Path) -> PathBuf {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".index.tmp");
    db_path.with_file_name(name)
}

fn le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

fn le_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}

/// Serialises the index. Called with the read lock held, so it only copies
/// bytes: one allocation, no per-key work beyond the copy.
pub fn encode(id: u64, covered: u64, tail: Tail, index: &Index) -> Vec<u8> {
    let body: usize = index
        .keys()
        .map(|key| ENTRY_OVERHEAD + key.len())
        .sum::<usize>();
    let mut out = Vec::with_capacity(HEADER_LEN + body + TRAILER_LEN);
    out.extend_from_slice(&SIGNATURE);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // flags
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&covered.to_le_bytes());
    out.extend_from_slice(&tail.frame_start.to_le_bytes());
    out.extend_from_slice(&tail.anchor.to_le_bytes());
    out.extend_from_slice(&(index.len() as u64).to_le_bytes());
    let header_crc = crc32c(&out);
    out.extend_from_slice(&header_crc.to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);
    for (key, entry) in index {
        out.extend_from_slice(&(key.len() as u16).to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&entry.offset.to_le_bytes());
        out.extend_from_slice(&entry.size.to_le_bytes());
    }
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Decodes and checks a snapshot file. The `Err` is the reason it is not
/// usable. Nothing is trusted before its checksum: the header checksum comes
/// first, so the entry count can be believed, and the checksum over the whole
/// file is checked before anything is built from the entries.
pub fn decode(bytes: &[u8]) -> Result<Snapshot, &'static str> {
    if bytes.len() < HEADER_LEN + TRAILER_LEN {
        return Err("snapshot file is shorter than its header");
    }
    if bytes[..8] != SIGNATURE {
        return Err("not a snapshot file");
    }
    if le_u32(&bytes[8..12]) != VERSION {
        return Err("snapshot has another version");
    }
    if crc32c(&bytes[..HEADER_LEN - 4]) != le_u32(&bytes[HEADER_LEN - 4..HEADER_LEN]) {
        return Err("snapshot header checksum mismatch");
    }
    if le_u32(&bytes[12..16]) != 0 {
        return Err("snapshot uses features this build does not know");
    }
    let id = le_u64(&bytes[16..24]);
    let covered = le_u64(&bytes[24..32]);
    let tail = Tail {
        frame_start: le_u64(&bytes[32..40]),
        anchor: le_u32(&bytes[40..44]),
    };
    let count = le_u64(&bytes[44..52]);

    let body_end = bytes.len() - TRAILER_LEN;
    // The count is checked against the size before anything is allocated for it.
    let min_entry = (ENTRY_OVERHEAD + 1) as u64;
    if count > (body_end - HEADER_LEN) as u64 / min_entry {
        return Err("snapshot entry count does not fit in the file");
    }
    if crc32c(&bytes[..body_end]) != le_u32(&bytes[body_end..]) {
        return Err("snapshot checksum mismatch");
    }
    if covered < HEADER_SIZE as u64 {
        return Err("snapshot covers less than the header");
    }
    if (covered == HEADER_SIZE as u64) != (tail.frame_start == 0) {
        return Err("snapshot's last frame does not fit its covered end");
    }
    if tail.frame_start != 0
        && tail
            .frame_start
            .checked_add(FRAME_OVERHEAD as u64)
            .is_none_or(|end| end > covered)
    {
        return Err("snapshot's last frame does not fit its covered end");
    }

    let count = count as usize;
    let threads = if count >= PARALLEL_ENTRIES {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
    } else {
        1
    };
    // A snapshot that fails on several threads is decoded again on one, so
    // that the reason given is always that of its first bad entry.
    let runs = if threads > 1 {
        decode_parallel(bytes, body_end, covered, count, threads)
            .or_else(|_| decode_run(bytes, body_end, covered, HEADER_LEN, count).map(|r| vec![r]))?
    } else {
        vec![decode_run(bytes, body_end, covered, HEADER_LEN, count)?]
    };
    let end = runs.last().map_or(HEADER_LEN, |(_, end)| *end);
    if end != body_end {
        return Err("snapshot has bytes after its last entry");
    }
    // The keys are sorted and distinct, which `BTreeMap::from_iter` notices
    // and builds the tree from in one pass.
    Ok(Snapshot {
        id,
        covered,
        tail,
        index: concat(runs).into_iter().collect(),
        file_len: bytes.len() as u64,
    })
}

/// Snapshots of at least this many entries are decoded on several threads:
/// most of the time goes into allocating the keys, and that scales.
const PARALLEL_ENTRIES: usize = 64 * 1024;

type Run = (Vec<(String, IndexEntry)>, usize);

/// The entries of all runs in one vector, which `BTreeMap::from_iter` then
/// takes over without copying it again.
fn concat(mut runs: Vec<Run>) -> Vec<(String, IndexEntry)> {
    if runs.len() == 1 {
        return runs.pop().map(|(entries, _)| entries).unwrap_or_default();
    }
    let mut all = Vec::with_capacity(runs.iter().map(|(entries, _)| entries.len()).sum());
    for (entries, _) in runs {
        all.extend(entries);
    }
    all
}

/// Decodes and checks `n` entries starting at `pos`, and returns them with
/// the position after the last one. The keys have to increase within the run.
fn decode_run(
    bytes: &[u8],
    body_end: usize,
    covered: u64,
    mut pos: usize,
    n: usize,
) -> Result<Run, &'static str> {
    let mut entries: Vec<(String, IndexEntry)> = Vec::with_capacity(n);
    for _ in 0..n {
        if body_end - pos < ENTRY_OVERHEAD {
            return Err("snapshot entry is cut short");
        }
        let key_len = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if !(1..=MAX_ID_LENGTH).contains(&key_len) || body_end - pos < ENTRY_OVERHEAD + key_len {
            return Err("snapshot key length out of range");
        }
        let key = std::str::from_utf8(&bytes[pos + 2..pos + 2 + key_len])
            .map_err(|_| "snapshot key is not valid UTF-8")?;
        let at = pos + 2 + key_len;
        let offset = le_u64(&bytes[at..]);
        let size = le_u32(&bytes[at + 8..]);
        if !(5..=MAX_DOCUMENT_SIZE).contains(&size) {
            return Err("snapshot document size out of range");
        }
        // The record has to lie inside the covered part of the log, after
        // the header.
        let end = offset.checked_add(put_op_len(key_len, size as usize) as u64);
        if offset < HEADER_SIZE as u64 || end.is_none_or(|end| end > covered) {
            return Err("snapshot entry points outside the covered log");
        }
        if let Some((previous, _)) = entries.last()
            && previous.as_str() >= key
        {
            return Err("snapshot keys are not in strictly increasing order");
        }
        entries.push((key.to_string(), IndexEntry { offset, size }));
        pos = at + 12;
    }
    Ok((entries, pos))
}

/// [`decode_run`] on `threads` threads. A first pass reads only the key
/// lengths, with the same bounds checks, to find where each thread's share of
/// the entries starts; the runs are then decoded at once, and the order is
/// checked where one run meets the next.
fn decode_parallel(
    bytes: &[u8],
    body_end: usize,
    covered: u64,
    count: usize,
    threads: usize,
) -> Result<Vec<Run>, &'static str> {
    let per = count.div_ceil(threads);
    let mut starts = Vec::with_capacity(threads);
    let mut pos = HEADER_LEN;
    for i in 0..count {
        if i % per == 0 {
            starts.push(pos);
        }
        if body_end - pos < ENTRY_OVERHEAD {
            return Err("snapshot entry is cut short");
        }
        let key_len = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if body_end - pos < ENTRY_OVERHEAD + key_len {
            return Err("snapshot key length out of range");
        }
        pos += ENTRY_OVERHEAD + key_len;
    }
    let runs: Result<Vec<Result<Run, &'static str>>, &'static str> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(starts.len());
        for (k, &start) in starts.iter().enumerate() {
            let n = per.min(count - k * per);
            // The system will give no more threads (a container's pids limit,
            // `TasksMax`, `ulimit -u`). The caller then decodes the whole
            // snapshot on one thread, where `Scope::spawn` ended the process.
            let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, move || {
                decode_run(bytes, body_end, covered, start, n)
            }) else {
                return Err("no thread to decode the snapshot on");
            };
            handles.push(handle);
        }
        Ok(handles
            .into_iter()
            .map(|h| h.join().unwrap_or(Err("snapshot decoding failed")))
            .collect())
    });
    let runs = runs?.into_iter().collect::<Result<Vec<Run>, _>>()?;
    for pair in runs.windows(2) {
        let last = pair[0].0.last().map(|(key, _)| key);
        let first = pair[1].0.first().map(|(key, _)| key);
        if let (Some(last), Some(first)) = (last, first)
            && last >= first
        {
            return Err("snapshot keys are not in strictly increasing order");
        }
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Index, Tail) {
        let mut index = Index::new();
        index.insert(
            "a".into(),
            IndexEntry {
                offset: 50,
                size: 20,
            },
        );
        index.insert(
            "bb".into(),
            IndexEntry {
                offset: 100,
                size: 30,
            },
        );
        (
            index,
            Tail {
                frame_start: 90,
                anchor: 0xDEAD_BEEF,
            },
        )
    }

    #[test]
    fn round_trip() {
        let (index, tail) = sample();
        let bytes = encode(7, 200, tail, &index);
        let snap = decode(&bytes).unwrap();
        assert_eq!((snap.id, snap.covered, snap.tail), (7, 200, tail));
        assert_eq!(snap.index, index);
    }

    #[test]
    fn every_bit_flip_and_every_truncation_is_refused() {
        let (index, tail) = sample();
        let good = encode(7, 200, tail, &index);
        for bit in 0..good.len() * 8 {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(decode(&bad).is_err(), "bit {bit}");
        }
        for len in 0..good.len() {
            assert!(decode(&good[..len]).is_err(), "length {len}");
        }
    }

    #[test]
    fn a_last_frame_that_starts_at_the_end_of_the_offsets_is_refused() {
        let (index, _) = sample();
        for frame_start in [u64::MAX, u64::MAX - 27, u64::MAX - 100] {
            let tail = Tail {
                frame_start,
                anchor: 1,
            };
            let bytes = encode(7, 200, tail, &index);
            assert_eq!(
                decode(&bytes).err(),
                Some("snapshot's last frame does not fit its covered end")
            );
        }
    }

    #[test]
    fn an_empty_index_is_a_valid_snapshot() {
        let tail = Tail {
            frame_start: 0,
            anchor: 1,
        };
        let bytes = encode(1, HEADER_SIZE as u64, tail, &Index::new());
        assert_eq!(bytes.len(), HEADER_LEN + TRAILER_LEN);
        assert!(decode(&bytes).unwrap().index.is_empty());
    }

    /// An index big enough to be decoded on several threads; every key is
    /// 9 bytes long, so an entry is 23 bytes.
    fn large() -> (Index, Vec<u8>) {
        let n = PARALLEL_ENTRIES + 4321;
        let index: Index = (0..n)
            .map(|i| {
                let entry = IndexEntry {
                    offset: 32 + i as u64 * 40,
                    size: 20,
                };
                (format!("k{i:08}"), entry)
            })
            .collect();
        let tail = Tail {
            frame_start: 32,
            anchor: 9,
        };
        let covered = 32 + n as u64 * 40 + 100;
        let bytes = encode(3, covered, tail, &index);
        (index, bytes)
    }

    fn entry_at(i: usize) -> usize {
        HEADER_LEN + i * (ENTRY_OVERHEAD + 9)
    }

    /// The body checksum, made right again after an edit.
    fn reseal(bytes: &mut [u8]) {
        let body_end = bytes.len() - TRAILER_LEN;
        let crc = crc32c(&bytes[..body_end]);
        bytes[body_end..].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn a_large_snapshot_decodes_to_the_same_index() {
        let (index, bytes) = large();
        let snap = decode(&bytes).unwrap();
        assert_eq!(snap.index, index);
        let body_end = bytes.len() - TRAILER_LEN;
        let (one, end) =
            decode_run(&bytes, body_end, snap.covered, HEADER_LEN, index.len()).unwrap();
        assert_eq!(end, body_end);
        assert_eq!(one.into_iter().collect::<Index>(), index);
    }

    #[test]
    fn keys_out_of_order_where_two_threads_meet_are_refused() {
        let (index, good) = large();
        let n = index.len();
        // Wherever one thread's share ends, for any number of threads.
        for threads in 2..=8 {
            let per = n.div_ceil(threads);
            let (a, b) = (entry_at(per - 1), entry_at(per));
            let mut bad = good.clone();
            let first = bad[a..b].to_vec();
            let len = b - a;
            bad.copy_within(b..b + len, a);
            bad[b..b + len].copy_from_slice(&first);
            reseal(&mut bad);
            assert_eq!(
                decode(&bad).err(),
                Some("snapshot keys are not in strictly increasing order"),
                "{threads} threads"
            );
        }
    }

    #[test]
    fn a_bad_entry_deep_in_a_large_snapshot_gives_the_first_reason() {
        let (index, good) = large();
        // A document size out of range near the end, and a key that is not
        // UTF-8 earlier: the earlier one is the reason.
        let mut bad = good.clone();
        let late = entry_at(index.len() - 10) + 2 + 9 + 8;
        bad[late..late + 4].copy_from_slice(&0u32.to_le_bytes());
        let early = entry_at(1000) + 3;
        bad[early] = 0xFF;
        reseal(&mut bad);
        assert_eq!(decode(&bad).err(), Some("snapshot key is not valid UTF-8"));
        // A key length that runs past the end.
        let mut bad = good;
        let at = entry_at(index.len() / 2);
        bad[at..at + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        reseal(&mut bad);
        assert!(decode(&bad).is_err());
    }
}
