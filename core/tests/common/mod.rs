//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::collections::BTreeMap;

use segmentum_core::{Database, HEADER_SIZE};

/// The logical content of a database: id to the exact BSON bytes of the document.
pub type State = BTreeMap<String, Vec<u8>>;

/// Reads every document through `find`, which verifies each record's checksum.
pub fn state_of(db: &mut Database) -> State {
    let mut state = State::new();
    for id in db.list() {
        let doc = db.find(&id).unwrap().expect("listed id must be found");
        state.insert(id, doc.to_vec().unwrap());
    }
    state
}

/// The bytes of a document as they are stored.
pub fn bytes_of(doc: &bson::Document) -> Vec<u8> {
    doc.to_vec().unwrap()
}

/// The database id the tests give to headers they build themselves.
pub const TEST_ID: u64 = 0x0123_4567_89AB_CDEF;

/// A header with the given fields and a correct checksum, built here
/// independently of the library.
pub fn header_bytes(version: u32, flags: u32, id: u64, reserved: [u8; 4]) -> [u8; HEADER_SIZE] {
    let mut h = [0u8; HEADER_SIZE];
    h[..8].copy_from_slice(&[0x89, b'S', b'E', b'G', 0x0D, 0x0A, 0x1A, 0x00]);
    h[8..12].copy_from_slice(&version.to_le_bytes());
    h[12..16].copy_from_slice(&flags.to_le_bytes());
    h[16..24].copy_from_slice(&id.to_le_bytes());
    h[24..28].copy_from_slice(&reserved);
    let crc = crc32c::crc32c(&h[..28]);
    h[28..].copy_from_slice(&crc.to_le_bytes());
    h
}

/// The database id stored in the header of the file at `path`.
pub fn id_in_file(path: &std::path::Path) -> u64 {
    let bytes = std::fs::read(path).unwrap();
    u64::from_le_bytes(bytes[16..24].try_into().unwrap())
}

/// Small deterministic generator (xorshift64*), so tests need no extra crate.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// A number in `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
