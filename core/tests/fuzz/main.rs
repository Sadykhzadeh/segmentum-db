//! The fuzz targets of `fuzz/`, run as ordinary tests: each one is given a
//! fixed number of inputs made by mutating valid files with a seeded generator,
//! so that a parser panic, a hang or a broken invariant shows up in `cargo
//! test` without a fuzzer. `SEGMENTUM_FUZZ_INPUTS` sets the number per target
//! (1,500 for files, which cost an fsync or three each, 20,000 for
//! snapshots, 2,000 for definition files and 300 for index orders). Under cargo-fuzz the same checks run on the fuzzer's inputs: see
//! CONTRIBUTING.md.

#[path = "../common/mod.rs"]
mod common;
mod harness;

use std::time::Instant;

use common::Rng;

fn inputs(default: u64) -> u64 {
    std::env::var("SEGMENTUM_FUZZ_INPUTS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(default)
}

/// Values that sit on the edges of the length and count fields.
const EDGES: [u32; 12] = [
    0,
    1,
    2,
    5,
    255,
    256,
    257,
    0xFFFF,
    0x0100_0000,
    0x0400_0000,
    0x7FFF_FFFF,
    0xFFFF_FFFF,
];

/// One random change to `bytes`.
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>) {
    let len = bytes.len().max(1) as u64;
    let at = rng.below(len) as usize;
    match rng.below(9) {
        0 if !bytes.is_empty() => bytes[at] ^= 1 << rng.below(8),
        1 if !bytes.is_empty() => bytes[at] = rng.next() as u8,
        2 if !bytes.is_empty() => bytes[at] = [0, 0xFF, 1, 2][rng.below(4) as usize],
        3 => bytes.truncate(at),
        4 => {
            let extra = rng.below(64) as usize;
            let fill = if rng.below(2) == 0 {
                0
            } else {
                rng.next() as u8
            };
            bytes.extend((0..extra).map(|_| fill));
        }
        5 if !bytes.is_empty() => {
            let n = (rng.below(32) as usize + 1).min(bytes.len() - at);
            let piece = bytes[at..at + n].to_vec();
            let to = rng.below(len) as usize;
            bytes.splice(to..to, piece);
        }
        6 if !bytes.is_empty() => {
            let n = (rng.below(32) as usize + 1).min(bytes.len() - at);
            bytes.drain(at..at + n);
        }
        7 if bytes.len() >= 4 => {
            let at = at.min(bytes.len() - 4);
            let value = EDGES[rng.below(EDGES.len() as u64) as usize];
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        8 if bytes.len() >= 2 => {
            let at = at.min(bytes.len() - 2);
            let value = EDGES[rng.below(EDGES.len() as u64) as usize] as u16;
            bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        _ => {}
    }
}

/// Runs `target` over `n` inputs, each one to four mutations of one of the
/// `seeds`, with the mode byte cycling through its four values.
fn run(name: &str, seed: u64, n: u64, seeds: &[Vec<u8>], target: fn(&[u8])) {
    let mut rng = Rng::new(seed);
    let started = Instant::now();
    for i in 0..n {
        let mut bytes = seeds[rng.below(seeds.len() as u64) as usize].clone();
        for _ in 0..=rng.below(4) {
            mutate(&mut rng, &mut bytes);
        }
        let mut input = vec![(i & 3) as u8];
        input.extend_from_slice(&bytes);
        target(&input);
    }
    eprintln!("{name}: {n} inputs in {:?}", started.elapsed());
}

#[test]
fn database_file_target() {
    let fixture = harness::fixture();
    let header_only = fixture.log[..32].to_vec();
    let first_frames = fixture.log[..fixture.log.len() / 2].to_vec();
    let seeds = [
        fixture.log.clone(),
        header_only,
        first_frames,
        Vec::new(),
        harness::nested_log(),
    ];
    run(
        "open_file",
        0xF11E,
        inputs(1_500),
        &seeds,
        harness::check_database_file,
    );
}

#[test]
fn snapshot_target() {
    let fixture = harness::fixture();
    let seeds = [fixture.snapshot.clone()];
    run(
        "snapshot_index",
        0x5AAA,
        inputs(20_000),
        &seeds,
        harness::check_snapshot,
    );
}

#[test]
fn definitions_target() {
    let seeds = [harness::definitions_seed().to_vec(), Vec::new()];
    run(
        "definitions",
        0xDEF5,
        inputs(2_000),
        &seeds,
        harness::check_definitions,
    );
}

#[test]
fn index_order_target() {
    let mut rng = Rng::new(0x5EED5);
    let mut seeds = vec![harness::values_seed(), harness::nested_values_seed()];
    for _ in 0..4 {
        let len = 20 + rng.below(160) as usize;
        seeds.push((0..len).map(|_| rng.next() as u8).collect());
    }
    run(
        "index_order",
        0x0DE4,
        inputs(300),
        &seeds,
        harness::check_index_order,
    );
}

/// Writes the seeds of the targets (a valid log, one of documents nested around
/// the limit, a valid snapshot, a valid definitions file, a document of values of
/// every type and documents nested around the limit, each with the mode bytes)
/// to `$SEGMENTUM_FUZZ_SEEDS/<target>`, as a starting corpus for cargo-fuzz.
/// Run with `--ignored`.
#[test]
#[ignore = "writes files; see CONTRIBUTING.md"]
fn write_seed_corpus() {
    let root = std::path::PathBuf::from(
        std::env::var_os("SEGMENTUM_FUZZ_SEEDS").expect("set SEGMENTUM_FUZZ_SEEDS to a directory"),
    );
    let fixture = harness::fixture();
    for (target, name, bytes) in [
        ("open_file", "valid", fixture.log.clone()),
        ("open_file", "nested", harness::nested_log()),
        ("snapshot_index", "valid", fixture.snapshot.clone()),
        ("definitions", "valid", harness::definitions_seed().to_vec()),
        ("index_order", "valid", harness::values_seed()),
        ("index_order", "nested", harness::nested_values_seed()),
    ] {
        let dir = root.join(target);
        std::fs::create_dir_all(&dir).unwrap();
        for mode in [0u8, 1, 3] {
            let mut seed = vec![mode];
            seed.extend_from_slice(&bytes);
            std::fs::write(dir.join(format!("{name}-mode-{mode}")), seed).unwrap();
        }
    }
}

/// Inputs that crashed a target once. The harness reads no corpus directory, so
/// each is built here from the valid seed. A snapshot whose last frame starts at
/// the end of the 64-bit offsets (`u64::MAX`, or so close that adding the size
/// of a frame overflows) used to panic in the decoder in debug builds; with the
/// checksums recomputed it must be refused and the log walked instead.
#[test]
fn inputs_that_crashed_a_target_are_replayed() {
    let fixture = harness::fixture();
    for start in [u64::MAX, u64::MAX - 27, u64::MAX - 100] {
        let mut snapshot = fixture.snapshot.clone();
        snapshot[32..40].copy_from_slice(&start.to_le_bytes());
        for mode in [0u8, 1] {
            let mut input = vec![mode];
            input.extend_from_slice(&snapshot);
            harness::check_snapshot(&input);
        }
    }
}

/// The unmutated seeds pass their targets, in every mode: a guard against a
/// harness that fails everything, or that skips what it should check.
#[test]
fn seeds_pass() {
    let fixture = harness::fixture();
    for mode in [0u8, 1, 2, 3] {
        for log in [&fixture.log, &harness::nested_log()] {
            let mut input = vec![mode];
            input.extend_from_slice(log);
            harness::check_database_file(&input);
        }
        let mut input = vec![mode];
        input.extend_from_slice(&fixture.snapshot);
        harness::check_snapshot(&input);
        let mut input = vec![mode];
        input.extend_from_slice(harness::definitions_seed());
        harness::check_definitions(&input);
        for values in [harness::values_seed(), harness::nested_values_seed()] {
            let mut input = vec![mode];
            input.extend_from_slice(&values);
            harness::check_index_order(&input);
        }
    }
}
