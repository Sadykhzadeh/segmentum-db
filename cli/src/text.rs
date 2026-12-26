//! Text files as Windows tools write them.

use std::io;

/// Decodes the bytes of a text file: UTF-8, with or without a byte order
/// mark, or UTF-16 with one. Windows PowerShell 5.1 writes UTF-16 LE with a
/// mark by default (`>` and `Out-File`), and UTF-8 with a mark when asked;
/// Notepad offers both. Without a mark the bytes must be UTF-8.
pub fn decode(bytes: Vec<u8>) -> io::Result<String> {
    let utf16 = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let (units, odd) = bytes.as_chunks::<2>();
        if !odd.is_empty() {
            return Err(invalid("UTF-16 text with an odd number of bytes"));
        }
        let mut text = String::with_capacity(units.len());
        for c in char::decode_utf16(units.iter().map(|u| unit(*u))) {
            text.push(c.map_err(|_| {
                let line = 1 + text.matches('\n').count();
                invalid(&format!(
                    "stream did not contain valid UTF-16 at line {line}"
                ))
            })?);
        }
        Ok(text)
    };
    // The line of the first byte that is not UTF-8.
    let utf8 = |bytes: &[u8], e: std::str::Utf8Error| {
        let line = 1 + bytes[..e.valid_up_to()]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
        invalid(&format!(
            "stream did not contain valid UTF-8 at line {line}"
        ))
    };
    match bytes.as_slice() {
        [0xEF, 0xBB, 0xBF, rest @ ..] => std::str::from_utf8(rest)
            .map(str::to_string)
            .map_err(|e| utf8(rest, e)),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8(bytes).map_err(|e| utf8(e.as_bytes(), e.utf8_error())),
    }
}

/// Whether a file that starts with `start` is UTF-16 by its byte order mark.
pub fn is_utf16(start: &[u8]) -> bool {
    start.starts_with(&[0xFF, 0xFE]) || start.starts_with(&[0xFE, 0xFF])
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_encoding_windows_tools_write_decodes_to_the_same_text() {
        let text = "put {\"_id\": \"é\"}\r\ncount\n";
        let mut le = vec![0xFF, 0xFE];
        let mut be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            le.extend(unit.to_le_bytes());
            be.extend(unit.to_be_bytes());
        }
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(text.as_bytes());
        for bytes in [text.as_bytes().to_vec(), bom, le, be] {
            assert_eq!(decode(bytes).unwrap(), text);
        }
    }

    #[test]
    fn bad_text_is_an_error() {
        assert!(decode(vec![0xC3]).is_err());
        assert!(decode(vec![0xFF, 0xFE, 0x41]).is_err());
        // A lone surrogate on the third line, in both byte orders.
        let le = [0xFF, 0xFE, b'a', 0, b'\n', 0, b'\n', 0, 0x00, 0xD8];
        let be = [0xFE, 0xFF, 0, b'a', 0, b'\n', 0, b'\n', 0xD8, 0x00];
        for bytes in [le, be] {
            assert_eq!(
                decode(bytes.to_vec()).unwrap_err().to_string(),
                "stream did not contain valid UTF-16 at line 3"
            );
        }
        assert_eq!(decode(Vec::new()).unwrap(), "");
    }
}
