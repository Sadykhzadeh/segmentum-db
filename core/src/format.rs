//! On-disk format 1: the file header and commit frames. FORMAT.md is the
//! specification; this module is the only code that knows the byte layout.

use std::ops::Range;

use crc32c::{crc32c, crc32c_append};

use crate::error::{DbError, Result};
use crate::{MAX_DOCUMENT_SIZE, MAX_ID_LENGTH};

/// File signature. The high bit of the first byte catches 7-bit transfers, the
/// CR LF pair catches newline translation, 0x1A stops a DOS `type`, and the
/// final zero byte keeps the file from ever being mistaken for text.
pub const SIGNATURE: [u8; 8] = [0x89, b'S', b'E', b'G', 0x0D, 0x0A, 0x1A, 0x00];

/// The format version this build reads and writes.
pub const FORMAT_VERSION: u32 = 1;

/// Size of the file header in bytes.
pub const HEADER_SIZE: usize = 32;

/// Feature flags this build understands. A file with any other flag set is refused.
const KNOWN_FEATURES: u32 = 0;

/// Bytes covered by the header checksum: everything before the checksum itself.
const HEADER_CRC_OFFSET: usize = HEADER_SIZE - 4;

/// Frame header: payload length (u32), operation count (u32) and a CRC-32C of
/// those eight bytes. The checksum lets a scan reject an offset that does not
/// start a frame after reading twelve bytes, without touching the payload.
pub const FRAME_HEADER_SIZE: usize = 12;

/// Bytes of the frame header that its own checksum covers.
const FRAME_HEADER_CRC_OFFSET: usize = 8;

/// Frame trailer: one CRC-32C.
pub const FRAME_TRAILER_SIZE: usize = 4;

/// Bytes a frame adds around its operations.
pub const FRAME_OVERHEAD: usize = FRAME_HEADER_SIZE + FRAME_TRAILER_SIZE;

const OP_PUT: u8 = 1;
const OP_DELETE: u8 = 2;

/// Bytes a put adds around its key and document: kind, key length, document
/// length and checksum.
pub const PUT_OVERHEAD: usize = 1 + 2 + 4 + 4;

/// Bytes a delete adds around its key: kind, key length and checksum.
const DELETE_OVERHEAD: usize = 1 + 2 + 4;

/// Smallest valid BSON document: a length and a terminating zero byte.
const MIN_DOCUMENT_SIZE: usize = 5;

/// Smallest operation: a delete of a one-byte key.
const MIN_OP_SIZE: usize = DELETE_OVERHEAD + 1;

/// Smallest frame: the overhead around a single minimal operation.
pub const MIN_FRAME_SIZE: usize = FRAME_OVERHEAD + MIN_OP_SIZE;

/// Largest payload (all operations of one frame) in bytes: 64 MiB, room for
/// four documents of the maximum size.
pub const MAX_FRAME_PAYLOAD: usize = 64 * 1024 * 1024;

/// Largest number of operations in one frame.
pub const MAX_FRAME_OPERATIONS: usize = 1 << 20;

/// Encoded size of a put operation.
pub fn put_op_len(key_len: usize, doc_len: usize) -> usize {
    PUT_OVERHEAD + key_len + doc_len
}

/// Encoded size of a delete operation.
fn delete_op_len(key_len: usize) -> usize {
    DELETE_OVERHEAD + key_len
}

/// The header of a new database file.
pub fn encode_header() -> [u8; HEADER_SIZE] {
    let mut header = [0u8; HEADER_SIZE];
    header[..8].copy_from_slice(&SIGNATURE);
    header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    // Feature flags (12..16) and reserved bytes (16..28) stay zero.
    let crc = crc32c(&header[..HEADER_CRC_OFFSET]);
    header[HEADER_CRC_OFFSET..].copy_from_slice(&crc.to_le_bytes());
    header
}

/// True if `bytes` is a strict prefix of the header this build writes: a file
/// whose creation was interrupted before the header was fully written.
pub fn is_partial_header(bytes: &[u8]) -> bool {
    bytes.len() < HEADER_SIZE && encode_header().starts_with(bytes)
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Checks a header read from disk. Order matters: the signature and the
/// version are looked at before the checksum, so a file from another version
/// is reported as such even if its header layout differs.
pub fn check_header(header: &[u8; HEADER_SIZE]) -> Result<()> {
    if header[..8] != SIGNATURE {
        return Err(DbError::NotADatabase);
    }
    let version = le_u32(&header[8..12]);
    if version != FORMAT_VERSION {
        return Err(DbError::UnsupportedVersion {
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let corrupt = |reason: &str| DbError::CorruptedData {
        offset: 0,
        reason: reason.to_string(),
    };
    if crc32c(&header[..HEADER_CRC_OFFSET]) != le_u32(&header[HEADER_CRC_OFFSET..]) {
        return Err(corrupt("header checksum mismatch"));
    }
    let unknown = le_u32(&header[12..16]) & !KNOWN_FEATURES;
    if unknown != 0 {
        return Err(DbError::UnsupportedFeatures { flags: unknown });
    }
    if header[16..HEADER_CRC_OFFSET].iter().any(|&b| b != 0) {
        return Err(corrupt("reserved header bytes are not zero"));
    }
    Ok(())
}

/// Why a byte range is not a valid frame.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// The buffer ends before the frame does.
    Truncated,
    /// The frame violates a structural rule or fails a checksum.
    Invalid(&'static str),
}

impl FrameError {
    pub fn reason(&self) -> &'static str {
        match self {
            FrameError::Truncated => "incomplete frame",
            FrameError::Invalid(reason) => reason,
        }
    }
}

/// Validates a frame header and returns the total frame length it declares.
/// The range checks come before the checksum because they are cheaper and
/// reject almost every offset of ordinary data.
pub fn declared_frame_len(header: &[u8]) -> std::result::Result<usize, FrameError> {
    if header.len() < FRAME_HEADER_SIZE {
        return Err(FrameError::Truncated);
    }
    let payload = le_u32(&header[0..4]) as usize;
    let count = le_u32(&header[4..8]) as usize;
    if count == 0 || count > MAX_FRAME_OPERATIONS {
        return Err(FrameError::Invalid("operation count out of range"));
    }
    if payload > MAX_FRAME_PAYLOAD || payload < count * MIN_OP_SIZE {
        return Err(FrameError::Invalid("payload length out of range"));
    }
    if crc32c(&header[..FRAME_HEADER_CRC_OFFSET]) != le_u32(&header[FRAME_HEADER_CRC_OFFSET..]) {
        return Err(FrameError::Invalid("frame header checksum mismatch"));
    }
    Ok(FRAME_HEADER_SIZE + payload + FRAME_TRAILER_SIZE)
}

/// One operation of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Put,
    Delete,
}

/// An operation read out of a verified frame.
#[derive(Debug)]
pub struct Op<'a> {
    pub kind: OpKind,
    pub key: &'a str,
    /// The document bytes of a put, empty for a delete.
    pub value: &'a [u8],
    /// Offset of the operation from the start of the frame.
    pub offset: usize,
}

/// Where the parts of one encoded operation sit, relative to its first byte.
struct RawOp {
    kind: u8,
    key: Range<usize>,
    value: Range<usize>,
    crc: u32,
    end: usize,
}

/// Parses the operation starting at `bytes[0]`. With `check_crc` the
/// operation's own checksum is verified as well.
fn parse_op(bytes: &[u8], check_crc: bool) -> std::result::Result<RawOp, &'static str> {
    const CUT: &str = "operation is cut short";
    let kind = *bytes.first().ok_or(CUT)?;
    if kind != OP_PUT && kind != OP_DELETE {
        return Err("unknown operation kind");
    }
    if bytes.len() < 3 {
        return Err(CUT);
    }
    let key_len = u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
    if !(1..=MAX_ID_LENGTH).contains(&key_len) {
        return Err("key length out of range");
    }
    let key = 3..3 + key_len;
    let (value, body_end) = if kind == OP_PUT {
        let len_at = key.end;
        if bytes.len() < len_at + 4 {
            return Err(CUT);
        }
        let doc_len = le_u32(&bytes[len_at..]) as usize;
        if !(MIN_DOCUMENT_SIZE..=MAX_DOCUMENT_SIZE as usize).contains(&doc_len) {
            return Err("document length out of range");
        }
        let start = len_at + 4;
        (start..start + doc_len, start + doc_len)
    } else {
        (key.end..key.end, key.end)
    };
    let end = body_end + 4;
    if bytes.len() < end {
        return Err(CUT);
    }
    let crc = le_u32(&bytes[body_end..end]);
    if check_crc && crc32c(&bytes[..body_end]) != crc {
        return Err("operation checksum mismatch");
    }
    if std::str::from_utf8(&bytes[key.clone()]).is_err() {
        return Err("key is not valid UTF-8");
    }
    Ok(RawOp {
        kind,
        key,
        value,
        crc,
        end,
    })
}

/// Verifies one stored put operation (as found through the index) and returns
/// its document bytes. `bytes` must be exactly the operation.
pub fn check_put_op<'a>(
    bytes: &'a [u8],
    key: &str,
    doc_len: usize,
) -> std::result::Result<&'a [u8], &'static str> {
    let op = parse_op(bytes, true)?;
    if op.kind != OP_PUT || op.end != bytes.len() || op.value.len() != doc_len {
        return Err("record does not match the index");
    }
    if &bytes[op.key] != key.as_bytes() {
        return Err("record key does not match the index");
    }
    Ok(&bytes[op.value])
}

/// A frame whose structure and every checksum have been verified.
pub struct Frame<'a> {
    bytes: &'a [u8],
    count: usize,
}

impl<'a> Frame<'a> {
    /// Verifies the frame at the start of `bytes`: header bounds, every
    /// operation (structure and checksum) and the trailer checksum. Trailing
    /// bytes after the frame are ignored.
    pub fn parse(bytes: &'a [u8]) -> std::result::Result<Frame<'a>, FrameError> {
        let total = declared_frame_len(bytes)?;
        if bytes.len() < total {
            return Err(FrameError::Truncated);
        }
        let bytes = &bytes[..total];
        let count = le_u32(&bytes[4..8]) as usize;
        let payload = &bytes[FRAME_HEADER_SIZE..total - FRAME_TRAILER_SIZE];

        let mut running = crc32c(&bytes[..FRAME_HEADER_SIZE]);
        let mut pos = 0;
        for _ in 0..count {
            let op = parse_op(&payload[pos..], true).map_err(FrameError::Invalid)?;
            running = crc32c_append(running, &op.crc.to_le_bytes());
            pos += op.end;
        }
        if pos != payload.len() {
            return Err(FrameError::Invalid("operations do not fill the frame"));
        }
        if running != le_u32(&bytes[total - FRAME_TRAILER_SIZE..]) {
            return Err(FrameError::Invalid("frame checksum mismatch"));
        }
        Ok(Frame { bytes, count })
    }

    /// The operations in order.
    pub fn ops(&self) -> Ops<'a> {
        Ops {
            payload: &self.bytes[FRAME_HEADER_SIZE..self.bytes.len() - FRAME_TRAILER_SIZE],
            pos: 0,
            remaining: self.count,
        }
    }
}

/// Iterator over the operations of a verified frame.
pub struct Ops<'a> {
    payload: &'a [u8],
    pos: usize,
    remaining: usize,
}

impl<'a> Iterator for Ops<'a> {
    type Item = Op<'a>;

    fn next(&mut self) -> Option<Op<'a>> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        // The frame was verified, so this cannot fail; stop quietly if it does.
        let bytes = &self.payload[self.pos..];
        let raw = parse_op(bytes, false).ok()?;
        let op = Op {
            kind: if raw.kind == OP_PUT {
                OpKind::Put
            } else {
                OpKind::Delete
            },
            key: std::str::from_utf8(&bytes[raw.key]).ok()?,
            value: &bytes[raw.value],
            offset: FRAME_HEADER_SIZE + self.pos,
        };
        self.pos += raw.end;
        Some(op)
    }
}

/// Builds one frame in memory so it can be written with a single call.
pub struct FrameBuilder {
    buf: Vec<u8>,
    crcs: Vec<u32>,
}

impl FrameBuilder {
    pub fn new() -> Self {
        FrameBuilder {
            buf: vec![0; FRAME_HEADER_SIZE],
            crcs: Vec::new(),
        }
    }

    /// Bytes of operations added so far.
    pub fn payload_len(&self) -> usize {
        self.buf.len() - FRAME_HEADER_SIZE
    }

    pub fn operation_count(&self) -> usize {
        self.crcs.len()
    }

    /// Refuses an operation of `op_len` bytes that would break a frame limit.
    fn reserve(&self, op_len: usize) -> Result<()> {
        if self.crcs.len() >= MAX_FRAME_OPERATIONS {
            return Err(DbError::BatchTooManyOperations {
                max: MAX_FRAME_OPERATIONS,
            });
        }
        let size = self.payload_len() + op_len;
        if size > MAX_FRAME_PAYLOAD {
            return Err(DbError::BatchTooLarge {
                size,
                max: MAX_FRAME_PAYLOAD,
            });
        }
        Ok(())
    }

    /// Appends a put and returns the operation's offset from the frame start.
    pub fn push_put(&mut self, key: &str, doc: &[u8]) -> Result<usize> {
        self.reserve(put_op_len(key.len(), doc.len()))?;
        let offset = self.buf.len();
        self.buf.push(OP_PUT);
        self.buf
            .extend_from_slice(&(key.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(key.as_bytes());
        self.buf
            .extend_from_slice(&(doc.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(doc);
        self.seal_op(offset);
        Ok(offset)
    }

    /// Appends a delete and returns the operation's offset from the frame start.
    pub fn push_delete(&mut self, key: &str) -> Result<usize> {
        self.reserve(delete_op_len(key.len()))?;
        let offset = self.buf.len();
        self.buf.push(OP_DELETE);
        self.buf
            .extend_from_slice(&(key.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(key.as_bytes());
        self.seal_op(offset);
        Ok(offset)
    }

    /// Appends an operation that is already encoded and verified, checksum
    /// included (compaction copies live puts this way).
    pub fn push_encoded(&mut self, op: &[u8]) -> Result<usize> {
        self.reserve(op.len())?;
        let offset = self.buf.len();
        self.buf.extend_from_slice(op);
        self.crcs.push(le_u32(&op[op.len() - 4..]));
        Ok(offset)
    }

    /// Appends the checksum of the operation that starts at `start`.
    fn seal_op(&mut self, start: usize) {
        let crc = crc32c(&self.buf[start..]);
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.crcs.push(crc);
    }

    /// Fills in the header, appends the trailer and returns the whole frame.
    pub fn finish(mut self) -> Vec<u8> {
        let payload = (self.buf.len() - FRAME_HEADER_SIZE) as u32;
        self.buf[0..4].copy_from_slice(&payload.to_le_bytes());
        self.buf[4..8].copy_from_slice(&(self.crcs.len() as u32).to_le_bytes());
        let header_crc = crc32c(&self.buf[..FRAME_HEADER_CRC_OFFSET]);
        self.buf[FRAME_HEADER_CRC_OFFSET..FRAME_HEADER_SIZE]
            .copy_from_slice(&header_crc.to_le_bytes());
        let mut crc = crc32c(&self.buf[..FRAME_HEADER_SIZE]);
        for op_crc in &self.crcs {
            crc = crc32c_append(crc, &op_crc.to_le_bytes());
        }
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_bytes(id: &str) -> Vec<u8> {
        bson::doc! { "_id": id, "v": 1 }.to_vec().unwrap()
    }

    #[test]
    fn crc32c_matches_the_castagnoli_check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
        // Appending must equal one pass over the concatenation.
        assert_eq!(
            crc32c_append(crc32c(b"1234"), b"56789"),
            crc32c(b"123456789")
        );
    }

    #[test]
    fn header_round_trips_and_has_the_documented_layout() {
        let header = encode_header();
        assert_eq!(header.len(), 32);
        assert_eq!(
            &header[..8],
            &[0x89, b'S', b'E', b'G', 0x0D, 0x0A, 0x1A, 0x00]
        );
        assert_eq!(&header[8..12], &1u32.to_le_bytes());
        assert!(header[12..28].iter().all(|&b| b == 0));
        assert_eq!(le_u32(&header[28..]), crc32c(&header[..28]));
        check_header(&header).unwrap();
    }

    #[test]
    fn every_single_bit_flip_in_the_header_is_refused() {
        let good = encode_header();
        for bit in 0..HEADER_SIZE * 8 {
            let mut bad = good;
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(check_header(&bad).is_err(), "bit {bit} was accepted");
        }
    }

    #[test]
    fn partial_headers_are_recognised() {
        let header = encode_header();
        for len in 0..HEADER_SIZE {
            assert!(is_partial_header(&header[..len]));
        }
        assert!(!is_partial_header(&header));
        assert!(!is_partial_header(b"hello"));
    }

    #[test]
    fn frame_round_trips_with_operation_offsets() {
        let a = doc_bytes("a");
        let b = doc_bytes("bb");
        let mut builder = FrameBuilder::new();
        let off_a = builder.push_put("a", &a).unwrap();
        let off_del = builder.push_delete("zz").unwrap();
        let off_b = builder.push_put("bb", &b).unwrap();
        assert_eq!(builder.operation_count(), 3);
        let bytes = builder.finish();

        assert_eq!(off_a, FRAME_HEADER_SIZE);
        assert_eq!(off_del, off_a + put_op_len(1, a.len()));
        assert_eq!(off_b, off_del + delete_op_len(2));
        assert_eq!(
            bytes.len(),
            FRAME_OVERHEAD + put_op_len(1, a.len()) + delete_op_len(2) + put_op_len(2, b.len())
        );

        let frame = Frame::parse(&bytes).unwrap();
        let ops: Vec<_> = frame.ops().collect();
        assert_eq!(ops.len(), 3);
        assert_eq!(
            (ops[0].kind, ops[0].key, ops[0].offset),
            (OpKind::Put, "a", off_a)
        );
        assert_eq!(ops[0].value, &a[..]);
        assert_eq!(
            (ops[1].kind, ops[1].key, ops[1].offset),
            (OpKind::Delete, "zz", off_del)
        );
        assert!(ops[1].value.is_empty());
        assert_eq!((ops[2].key, ops[2].offset), ("bb", off_b));

        // A stored operation can be checked on its own, the way `find` does.
        let op_bytes = &bytes[off_b..off_b + put_op_len(2, b.len())];
        assert_eq!(check_put_op(op_bytes, "bb", b.len()).unwrap(), &b[..]);
        assert!(check_put_op(op_bytes, "bx", b.len()).is_err());
        assert!(check_put_op(op_bytes, "bb", b.len() + 1).is_err());
    }

    #[test]
    fn every_bit_flip_in_a_frame_is_detected() {
        let mut builder = FrameBuilder::new();
        builder.push_put("k", &doc_bytes("k")).unwrap();
        builder.push_delete("gone").unwrap();
        let good = builder.finish();
        assert!(Frame::parse(&good).is_ok());
        for bit in 0..good.len() * 8 {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(Frame::parse(&bad).is_err(), "bit {bit} was accepted");
        }
    }

    #[test]
    fn every_truncation_of_a_frame_is_refused() {
        let mut builder = FrameBuilder::new();
        builder.push_put("k", &doc_bytes("k")).unwrap();
        let good = builder.finish();
        for len in 0..good.len() {
            assert!(Frame::parse(&good[..len]).is_err(), "length {len} accepted");
        }
    }

    #[test]
    fn frame_limits_are_enforced_by_the_builder() {
        let mut builder = FrameBuilder::new();
        let doc = vec![0u8; MAX_DOCUMENT_SIZE as usize];
        for _ in 0..3 {
            builder.push_put("big", &doc).unwrap();
        }
        // Three maximal documents fit, a fourth does not (framing overhead).
        assert!(matches!(
            builder.push_put("big", &doc),
            Err(DbError::BatchTooLarge { .. })
        ));
    }

    #[test]
    fn malformed_frame_headers_are_refused() {
        let seal = |header: &mut [u8; FRAME_HEADER_SIZE]| {
            let crc = crc32c(&header[..FRAME_HEADER_CRC_OFFSET]);
            header[FRAME_HEADER_CRC_OFFSET..].copy_from_slice(&crc.to_le_bytes());
        };
        let mut header = [0u8; FRAME_HEADER_SIZE];
        seal(&mut header);
        assert!(declared_frame_len(&header).is_err()); // zero operations
        header[4] = 1;
        seal(&mut header);
        assert!(declared_frame_len(&header).is_err()); // payload too small for one op
        header[0..4].copy_from_slice(&((MAX_FRAME_PAYLOAD + 1) as u32).to_le_bytes());
        seal(&mut header);
        assert!(declared_frame_len(&header).is_err());
        header[0..4].copy_from_slice(&(MAX_FRAME_PAYLOAD as u32).to_le_bytes());
        // Right ranges, but the checksum was not updated.
        assert_eq!(
            declared_frame_len(&header),
            Err(FrameError::Invalid("frame header checksum mismatch"))
        );
        seal(&mut header);
        assert_eq!(
            declared_frame_len(&header).unwrap(),
            FRAME_OVERHEAD + MAX_FRAME_PAYLOAD
        );
    }

    #[test]
    fn every_bit_flip_in_a_frame_header_is_refused() {
        let mut builder = FrameBuilder::new();
        builder.push_put("k", &doc_bytes("k")).unwrap();
        let good = builder.finish();
        assert!(declared_frame_len(&good).is_ok());
        for bit in 0..FRAME_HEADER_SIZE * 8 {
            let mut bad = good.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(
                declared_frame_len(&bad[..FRAME_HEADER_SIZE]).is_err(),
                "bit {bit} was accepted"
            );
        }
    }
}
