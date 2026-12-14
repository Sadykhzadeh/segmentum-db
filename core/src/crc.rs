//! CRC-32C (Castagnoli), the checksum of every frame, header and snapshot.
//!
//! Uses the CPU's CRC32 instruction when it has one (SSE 4.2 on x86-64, the
//! CRC extension on AArch64) and a slicing-by-8 table otherwise. Both give the
//! same value as the `crc32c` crate, which the tests use as an oracle. The two
//! CPU paths are the only unsafe code in the library.

#![allow(unsafe_code)]

const POLY: u32 = 0x82F6_3B78; // reflected Castagnoli polynomial

const TABLES: [[u32; 256]; 8] = make_tables();

const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            s += 1;
        }
        i += 1;
    }
    t
}

/// CRC-32C of `data`.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    crc32c_append(0, data)
}

/// Continues `crc`, the CRC-32C of some earlier bytes, over `data`: the result
/// is the CRC-32C of the earlier bytes followed by `data`.
pub(crate) fn crc32c_append(crc: u32, data: &[u8]) -> u32 {
    !update(!crc, data)
}

fn update(state: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU supports SSE 4.2, checked just above.
        return unsafe { hw_x86(state, data) };
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU supports the CRC extension, checked just above.
        return unsafe { hw_arm(state, data) };
    }
    software(state, data)
}

fn software(mut state: u32, data: &[u8]) -> u32 {
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ state;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        state = TABLES[7][(lo & 0xFF) as usize]
            ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ TABLES[4][(lo >> 24) as usize]
            ^ TABLES[3][(hi & 0xFF) as usize]
            ^ TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ TABLES[0][(hi >> 24) as usize];
    }
    for &b in rest {
        state = (state >> 8) ^ TABLES[0][((state ^ b as u32) & 0xFF) as usize];
    }
    state
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn hw_x86(state: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut s = state as u64;
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        s = _mm_crc32_u64(s, u64::from_le_bytes(*c));
    }
    let mut s = s as u32;
    for &b in rest {
        s = _mm_crc32_u8(s, b);
    }
    s
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn hw_arm(state: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let mut s = state;
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        s = __crc32cd(s, u64::from_le_bytes(*c));
    }
    for &b in rest {
        s = __crc32cb(s, b);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitwise(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            }
        }
        !c
    }

    #[test]
    fn check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    #[test]
    fn every_path_agrees_with_the_bitwise_definition_and_the_crc32c_crate() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let data: Vec<u8> = (0..1100)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        for start in 0..9 {
            for len in (0..80).chain([255, 256, 257, 1000, 1091]) {
                let d = &data[start..start + len];
                let want = bitwise(d);
                assert_eq!(crc32c(d), want, "start {start} len {len}");
                assert_eq!(!software(!0, d), want);
                assert_eq!(::crc32c::crc32c(d), want);
                let (a, b) = d.split_at(len / 3);
                assert_eq!(crc32c_append(crc32c(a), b), want);
            }
        }
    }
}
