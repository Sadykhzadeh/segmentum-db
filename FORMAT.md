# Segmentum file format 1

This document specifies the on-disk format written by Segmentum 0.2 and later.
A database is one file. It starts with a fixed header and continues with
commit frames, each holding one or more operations. Nothing else is in the
file. An independent implementation needs only this document.

Format 1 is not compatible with the files of version 0.1, which had no
signature, no version and no checksums. There is no converter: version 0.1
files are refused with an explicit message.

A database that is open has up to seven other files next to it, named after the
database file with a suffix appended. `.lock` (empty; the single-process lock,
see "Writing"), `.index` (the index snapshot, specified in "The index snapshot
file"), `.index.tmp` (a snapshot being written), `.compact` (a compaction being
written) and `.torn` (bytes cut off the end of a file, see "The sidecar") hold
nothing that the database file does not, and deleting any of them loses no
data. `.secondary` (the definitions of the secondary indexes, specified in "The
index definitions file") and `.secondary.tmp` (the definitions being written)
are different: the definitions exist nowhere else, so deleting `.secondary`
loses the list of indexes (never a document), and the database then opens
without indexes. On Unix every one of these files but the empty `.lock` is
created with the permissions of the database file, except that its owner may
always read and write it. Opening a database for writing removes a `.compact`,
`.index.tmp` or `.secondary.tmp` that a crash left, unless it has a `.lock` of
its own, which means somebody has opened a database of that name.

A reader of the documents needs only this file, and may ignore all of the
others.

## Conventions

- All integers are unsigned and little-endian.
- A checksum is CRC-32C (Castagnoli): polynomial `0x1EDC6F41` (reflected
  `0x82F63B78`), initial value `0xFFFFFFFF`, final XOR `0xFFFFFFFF`, as
  stored by x86-64 `crc32` and ARM64 `crc32c` instructions. The check value is
  `crc32c("123456789") = 0xE3069283`. The CRC of an empty input is 0, and the
  CRC of a concatenation is obtained by continuing from the previous result.
- Offsets are in bytes from the start of the file.

## File layout

```
+--------------+---------+---------+-----+---------+
| header (32)  | frame 0 | frame 1 | ... | frame n |
+--------------+---------+---------+-----+---------+
```

Frames follow each other with no padding and no gaps. A file with a header
and no frames is an empty database.

## Header (32 bytes at offset 0)

| Offset | Size | Field         | Value                                                   |
|-------:|-----:|---------------|---------------------------------------------------------|
|      0 |    8 | signature     | `89 53 45 47 0D 0A 1A 00`                               |
|      8 |    4 | version       | `1` for this format                                     |
|     12 |    4 | feature flags | `0`; every bit is reserved for a future feature         |
|     16 |    8 | database id   | random 64-bit number chosen when the file is created    |
|     24 |    4 | reserved      | all zero                                                |
|     28 |    4 | header CRC    | CRC-32C of bytes 0 to 27                                |

The **database id** names this file's history. It is chosen at random when the
file is created, is never changed by appending frames, and is replaced by a new
random id when compaction writes a new file: a compacted file is a different
file, in which every offset has moved. Anything that refers to offsets of a
file (an index snapshot, see below) records the id and is valid only for the
file that carries it. The id is not a secret and not a checksum; it only has
to be unlikely to repeat. The reference implementation draws it from the
standard library's randomly keyed hasher, fed with the clock, the process id
and a counter, and never uses 0. A reader accepts any id, including 0.

The signature is chosen the way the PNG signature is: the first byte has the
high bit set, so the file cannot be mistaken for text and 7-bit transfers
damage it; the `0D 0A` pair detects newline translation; `1A` stops a DOS
`type`; and the final zero byte keeps C string handling away from it. The
bytes `53 45 47` are the letters `SEG`.

Feature flags exist so that a later version can add features an older reader
must not touch: a reader refuses a file with any flag set that it does not
implement. A change that old readers can safely ignore needs neither a new
version nor a flag; anything else needs one or the other.

## Frame

A frame is the unit of commit. Everything in it is applied, or none of it.

```
+--------------------+----------------------------+----------------+
| frame header (12)  | operations (payload length)| trailer (4)    |
+--------------------+----------------------------+----------------+
```

### Frame header

| Offset | Size | Field          | Rule                                              |
|-------:|-----:|----------------|---------------------------------------------------|
|      0 |    4 | payload length | bytes of operations; at most 67,108,864 (64 MiB)  |
|      4 |    4 | operation count| 1 to 1,048,576; payload length at least 8 per op  |
|      8 |    4 | header CRC     | CRC-32C of bytes 0 to 7 of the frame header       |

A frame is therefore at most 12 + 67,108,864 + 4 bytes. The limits are the
largest a writer may produce and the largest a reader accepts. Each put adds 11 bytes and its key to its
document, so with one-byte keys three documents of the maximum size take
50,331,684 bytes of the payload and a fourth fits if it is at most 16,777,168
bytes (48 under the maximum); four of the maximum size do not fit.

The header CRC exists so that a reader can decide whether an offset starts a
frame after reading twelve bytes, without reading or checksumming the payload.
Recovery tests every offset behind a damaged frame, so this check is what
keeps that search linear (see "Opening a file and recovery"). A header whose
fields are in range but whose CRC does not match is not a frame.

### Operations

Operations are stored back to back, in the order they are applied. The count
in the frame header says how many there are, and they must fill the payload
exactly.

A put (kind 1) stores a document under a key:

| Size     | Field           | Rule                                            |
|---------:|-----------------|-------------------------------------------------|
|        1 | kind            | `01`                                            |
|        2 | key length      | 1 to 256                                        |
| key len  | key             | UTF-8                                           |
|        4 | document length | 5 to 16,777,216 (16 MiB)                        |
| doc len  | document        | one BSON document                               |
|        4 | operation CRC   | CRC-32C of every byte of this operation before it |

A delete (kind 2) removes a key:

| Size     | Field           | Rule                                            |
|---------:|-----------------|-------------------------------------------------|
|        1 | kind            | `02`                                            |
|        2 | key length      | 1 to 256                                        |
| key len  | key             | UTF-8                                           |
|        4 | operation CRC   | CRC-32C of every byte of this operation before it |

Any other kind byte is invalid; in particular a zero byte is, so a zero-filled
region never parses as an operation. The key is the document's `_id`: the
string itself, or for an ObjectId the 24 lowercase hexadecimal characters. A
put's document carries the same `_id`, so keys are redundant with the
documents; the redundancy lets an index be built without decoding any BSON.

### Trailer

| Size | Field     | Rule                                                           |
|-----:|-----------|----------------------------------------------------------------|
|    4 | frame CRC | CRC-32C over the 12 bytes of the frame header (including its CRC), followed by the operation CRCs of the frame, 4 bytes each, in order |

The frame CRC covers the frame header (the payload length and the operation
count, which no operation checksum covers) and chains the operation checksums,
so it also fixes the order and the number of operations. Each operation CRC
covers everything else.

### A frame verifies

A frame **verifies** if and only if all of these hold:

1. the header fields are within the ranges above and the header CRC is
   correct;
2. the file contains the whole frame (12 + payload length + 4 bytes);
3. exactly `operation count` operations parse from the payload, each with a
   valid kind, a key length and key (valid UTF-8), a document length in range
   for a put, and a stored operation CRC equal to the CRC of its bytes;
4. the operations end exactly at the end of the payload;
5. the frame CRC is correct.

### Semantics

Applying the frames in file order, a put sets the document of its key and a
delete removes the key. The state of the database is the result of all
operations of all verified frames. A writer never writes a delete of a key
that does not exist or an insert of a key that does; a reader applies the
operations as they are.

### Worked example

The 100-byte file produced by inserting `{ "_id": "a" }` and then deleting `a`
(two frames of one operation each; the test `format_example` writes exactly
these bytes, after replacing the random id of the file it writes, and the header
CRC that depends on it, with the one shown):

```
0000  89 53 45 47 0d 0a 1a 00  01 00 00 00 00 00 00 00   header: signature, version 1, flags 0
0010  ef cd ab 89 67 45 23 01  00 00 00 00 43 6e ba 4d   database id 0x0123456789abcdef, reserved, header CRC 0x4dba6e43
0020  1c 00 00 00 01 00 00 00  31 97 3d b6               frame 0: payload 28 bytes, 1 operation, header CRC
002c  01 01 00 61 10 00 00 00  10 00 00 00 02 5f 69 64   put, key length 1, key "a", document length 16,
003c  00 02 00 00 00 61 00 00  dc 7c b2 d0               BSON { _id: "a" }, operation CRC 0xd0b27cdc
0048  dd 62 3b ae                                        frame CRC 0xae3b62dd
004c  08 00 00 00 01 00 00 00  e8 1c 56 13               frame 1: payload 8 bytes, 1 operation, header CRC
0058  02 01 00 61 59 ea ec c1                            delete, key length 1, key "a", operation CRC
0060  14 2d f4 a6                                        frame CRC
```

The overhead of a one-operation frame is 16 bytes (frame header and trailer)
plus 11 bytes and the key for a put (kind, key length, document length,
checksum) or 7 bytes and the key for a delete.

## Writing

- A frame is written with a single write call at the end of the file and, when
  durability is on, followed by one fsync. The operations of a frame are
  never split over several writes.
- Frames are written one after another: a frame is only started after the
  previous one was written completely. This ordering is what the recovery rule
  below relies on.
- If the write or the fsync fails, the writer cuts the file back to where the
  frame started before it returns the error. If the cut-back fails, or the
  fsync failed (so that it is unknown whether the frame reached the disk), the
  writer must not write another frame to that file: the end of the file is not
  known. A reader that opens the file afterwards finds out what is there, by the
  rules below.
- A new file is created by writing the header, syncing the file and syncing
  its directory.
- The writer holds an exclusive lock on a lock file next to the database,
  named after it with `.lock` appended (`shop.sdb` gives `shop.sdb.lock`), while
  the database is open. The lock file is empty and not part of the format. On
  Unix this implementation also holds an advisory lock on the data file, which
  keeps out an opener that reaches the file under another name or after the
  lock file was deleted; it uses `flock`, which belongs to the open file and
  not to the process, so one reader may still have several handles to the file.
  A reader of the format may ignore both locks.
- One document can be read back without the rest of the file: the index
  records where the operation starts, and the reader verifies that
  operation's own CRC (and kind, key and lengths) before it decodes the BSON.

## Opening a file and recovery

1. A file of length 0 is a new database: write the header.
2. A file of fewer than 32 bytes is refused as not being a database, unless it
   consists only of zero bytes, or its bytes are a prefix of a header: the right
   signature, version and flags (as far as the file goes), any id, zero reserved
   bytes, and a header CRC that matches the bytes before it if the file reaches
   it (a file of 29 to 31 bytes has the first one to three bytes of the CRC, and
   they must equal the first bytes of the CRC-32C of bytes 0 to 27, as the file
   holds them). Both are a creation that was interrupted before the header was complete
   (the zeros are what a file system that extends a file before the bytes land
   can leave); the file contains no data, and a new header, with a new id, is
   written. Bytes inside the id cannot be checked, so a file that ends inside the
   id is accepted whatever the id bytes are. A file of exactly 32 bytes is
   rewritten only if all 32 are zero; otherwise it is a header with no frames,
   checked by step 3 and kept with its id. A file of 33 or more bytes is never
   rewritten, zeros or not.
3. The header is checked, in this order, and the file is refused at the first
   failure: the signature (not a Segmentum database, or one from version 0.1);
   the version (unsupported version); the header CRC (corruption at offset 0);
   the feature flags (unsupported features: any bit set that is not
   implemented); the reserved bytes (corruption: must be zero). The id is
   covered by the header CRC and has no other rule.
4. Frames are read from offset 32. Each frame that verifies is applied to the
   in-memory index, as a whole, after all of it has been checked. Nothing of a
   frame that does not verify is applied.
5. The walk ends either exactly at the end of the file (a clean file) or at
   the first byte `P` that does not begin a verifying frame. Then the rest of
   the file is searched (within the bound below): **for every offset `q` greater than `P` such that the
   file holds a complete frame at `q`, the frame at `q` is tested with the
   verification above.**
   - If some `q` verifies, valid data follows the damaged frame. Cutting the
     file at `P` would silently drop committed data, and a crash cannot have
     caused this (see below), so open fails with a corruption error that names
     `P` and the first such `q`. The file is not modified.
   - If no `q` verifies, nothing valid follows `P`: the bytes from `P` to the
     end are a write that a crash cut short. They are removed: the file is
     truncated to `P` and synced, and the database opens with the frames before
     `P`. This includes a zero-filled tail, which fails verification at its
     first byte. The removed bytes are not thrown away silently; see below.

### The sidecar

Before the file is truncated, an implementation that cuts a tail copies the
bytes from `P` to the end into a file next to the database, named after it
with `.torn` appended (`shop.sdb` gives `shop.sdb.torn`), and makes that copy
durable. An older sidecar is replaced. The copy is skipped if the tail is all
zero bytes, which carries no information. If the copy cannot be written, the
open fails and the database file is left as it was, so a tail is never removed
without having been saved. The implementation also reports the offset, the
number of bytes and whether they were all zero to its caller (here:
`Database::recovery`). The sidecar is not part of the format and is never read
back; it is there so that a person can look at a tail that was cut and decide
whether it was a torn write or a damaged commit. The one exception to saving is
the interrupted creation of step 2, whose bytes are a prefix of the header and
carry nothing.

### Why this rule

A writer starts a frame only after the previous one is complete, and with
fsync on only after it is durable. A crash therefore leaves at most one
incomplete frame, and it is the last thing in the file: nothing valid can come
after it. Conversely, a valid frame behind a bad one proves that the bad
frame was complete once, so it is damage to committed data, not a torn write.
The search covers every offset and not only the declared end of the bad
frame, because the length field is part of what can be damaged.

The search is cheap and bounded. A candidate offset needs a frame header
within the limits, with a correct header CRC, and a known operation kind
before anything else is read, so ordinary data is rejected after twelve bytes
and the search takes time linear in the size of the file. Only an offset that
passes those checks (by a 2^-32 chance in data nobody crafted, or on purpose
in a crafted file) costs more, and the cost is capped:

- A **candidate** is an offset behind `P` whose twelve header bytes pass the
  checks above, whose following byte is 1 or 2, and whose whole frame fits in
  the file. The search adds the full length of every candidate it starts to
  verify to a running total. If the total would exceed four times the number
  of bytes from `P + 1` to the end of the file, the search stops with no
  answer.
- With no answer the file is treated like one with a valid frame behind the
  damage: open refuses it and does not modify it, and verification reports
  corruption. Nothing is cut, so no committed data can be lost this way. An
  honest file never gets there: it has at most the frame the search is looking
  for.

The rule matters because verifying a candidate means reading its whole payload,
and a file built with a valid header at every few bytes, each claiming a large
payload, would otherwise cost time quadratic in its size.

### What the rule cannot do

- A damaged **last** frame looks exactly like a torn write and is cut off,
  with everything in it. A single flipped bit in the last frame therefore costs
  that frame (a batch is lost as a whole, never in part), but the frame is kept
  in the sidecar and the cut is reported. Frames written by compaction hold at
  most 100 operations, to limit what one damaged final frame can cost. Run
  verification (below) before opening a file you suspect, as it reports such a
  tail without cutting it.
- With fsync off, the operating system may write later pages of the file
  before earlier ones. After a power failure an unsynced file can then hold a
  valid frame behind a hole. The rule reports this as corruption (the safe
  direction) and does not drop the later frame.
- If the damaged final frame contains, inside a document, the bytes of a
  complete valid frame (for example a document that stores a Segmentum file as
  a binary value), the search finds that frame and the file is refused rather
  than cut. This is also the safe direction.
- Two faults in one file, a damaged frame followed by a torn write, leave
  nothing valid behind the damage and lose the damaged frame.

## Verification

Verification walks the whole file with the rules above and changes nothing:
it checks the header and every frame, counts frames and operations, and
reports the first byte that does not verify. A problem is a **torn tail** if
nothing valid follows it (open would cut the file there) and **corruption** if
a valid frame follows it (open would refuse the file). A header that does not
check is corruption at offset 0.

## What an implementation must refuse

A reader must refuse, and must not modify the file for, each of these:

- a file whose signature is not the one above;
- a version other than one it implements;
- a feature flag it does not implement;
- a header whose CRC does not match, or whose reserved bytes are not zero;
- damage that is followed by a valid frame (the corruption rule above).

A reader must never:

- apply part of a frame;
- apply a frame whose frame CRC or any operation CRC fails;
- return a document whose operation CRC does not verify;
- truncate the file at a failed frame while a valid frame follows it;
- copy a record into a new file without verifying its CRC first (compaction).

A writer must never write kinds other than 1 and 2, keys outside 1 to 256
bytes, documents outside 5 bytes to 16 MiB, frames with a payload above 64 MiB
or more than 1,048,576 operations, or an empty frame.

## Compaction

Compaction writes a new file next to the database, named after it with
`.compact` appended: the header, then the live documents in key order (bytewise
order of their ids, so that a prefix or a range is one run of the file), in
frames of at most 100 operations and 1 MiB of
payload (a single larger document gets a frame of its own). Every document is
verified as it is copied; if one fails, compaction stops and the database file
is untouched. The new file carries a new database id, different from the old
one. It is synced, renamed over the old one, and
the directory is synced where the platform supports it. A crash at any point
leaves either the old file complete (with a stray `.compact` file, which the
next open for writing removes) or the new file complete.

# The index snapshot file

A snapshot is a second file, next to the database, that holds the index (the
map from key to the place of its document) as of a known offset of the log. It
exists only to make opening fast: an implementation that never reads or writes
snapshots is complete, and one that does must treat a snapshot as a cache that
it checks, never as a source of truth. The reference implementation names it
after the database file with `.index` appended (`shop.sdb` gives
`shop.sdb.index`) and writes it to `shop.sdb.index.tmp` first.

All integers are unsigned and little-endian, checksums are CRC-32C, as above.

## Layout

```
+---------------+-----------+-----------+-----+-----------+--------------+
| header (56)   | entry 0   | entry 1   | ... | entry n-1 | file CRC (4) |
+---------------+-----------+-----------+-----+-----------+--------------+
```

### Header (56 bytes)

| Offset | Size | Field            | Value                                               |
|-------:|-----:|------------------|-----------------------------------------------------|
|      0 |    8 | signature        | `89 53 45 58 0D 0A 1A 00` (`\x89SEX`, CR LF, SUB, NUL) |
|      8 |    4 | version          | `1`                                                 |
|     12 |    4 | feature flags    | `0`; a reader refuses a snapshot with any bit set   |
|     16 |    8 | database id      | the id in the header of the log this describes      |
|     24 |    8 | covered offset   | end of the part of the log the snapshot covers, at least 32 |
|     32 |    8 | last frame start | offset of the last frame before the covered offset; 0 if the covered offset is 32 (no frame) |
|     40 |    4 | anchor           | the 4 bytes of the log that end at the covered offset: the trailer CRC of the last frame, or the header CRC of the log if the covered offset is 32 |
|     44 |    8 | entry count      | number of entries                                   |
|     52 |    4 | header CRC       | CRC-32C of bytes 0 to 51                            |

### Entries

Entries follow the header, in strictly increasing order of key (bytewise
comparison of the UTF-8 bytes), one per live key:

| Size    | Field           | Rule                                                    |
|--------:|-----------------|---------------------------------------------------------|
|       2 | key length      | 1 to 256                                                |
| key len | key             | UTF-8                                                   |
|       8 | offset          | offset in the log of the first byte (the kind byte) of the put operation that holds the current document |
|       4 | document length | 5 to 16,777,216: the length of the BSON document in that operation |

Every operation lies completely before the covered offset and after the log
header: `32 <= offset` and `offset + 11 + key length + document length <=
covered offset`.

### Trailer

| Size | Field    | Rule                                                              |
|-----:|----------|-------------------------------------------------------------------|
|    4 | file CRC | CRC-32C of every byte of the file before it (header and entries)  |

A worked check: a snapshot of the 100-byte log of the worked example above
(one frame of one put, then a frame that deletes it) has an entry count of 0,
covered offset 100, last frame start 76 and the trailer CRC of the second frame
(`14 2d f4 a6`) as its anchor; its length is 56 + 4 = 60 bytes.

## When a snapshot may be used

A reader uses a snapshot only if every one of these holds, and otherwise ignores
it as if it were not there and walks the whole log:

1. the file exists and can be read, is at least 60 bytes long, and starts with
   the signature and version 1;
2. the header CRC, the flags (zero), and then the file CRC are correct, and
   the entry count fits in the size of the file at 15 bytes per entry at least
   (checked before anything is allocated for it);
3. every entry obeys the rules above, with strictly increasing keys, and the
   last frame start is 0 exactly when the covered offset is 32, and otherwise
   at least 16 bytes before it;
4. the database id equals the id in the header of the log;
5. the covered offset is not beyond the end of the log;
6. a frame starts at the last frame start, its header verifies, it ends
   exactly at the covered offset, it verifies completely (as a frame does,
   above), and its trailer CRC equals the anchor; or, if the covered offset is
   32, the anchor equals the header CRC of the log.

When it is used, the index is the entries, and the log is read from the
covered offset on, frame by frame, exactly as in "Opening a file and
recovery" step 4 onwards: a frame that fails there is handled by the same
search and the same rule, with the offset of the covered end as the start of
the walk.

## What a snapshot proves and what it does not

Conditions 4 and 6 tie the snapshot to the log: the id says it is this file and
not one that was compacted, copied and diverged, or replaced; the last frame,
which is read and verified in full, and its checksum, which chains the
checksums of all its operations and its header, say that the log at the
covered offset is what it was when the snapshot was written. They do not prove
that every earlier byte is unchanged. **Open does not read, and so does not
check, the part of the log a snapshot covers.** Damage there is not noticed at
open. It is noticed when the damaged record is read (every read verifies the
record's own CRC, so wrong bytes are never returned) and by verification, which
always walks and checks the whole log and, if there is a snapshot, also checks
that it agrees with the log: that the entries equal the state the log has at
the covered offset. A snapshot that passes the conditions above but disagrees
with the log is a bad snapshot, not damage to the data: delete it.

## Writing

- The index is copied from the state of the log at some committed point; the
  covered offset is the end of the last committed frame at that point.
- The log is synced up to that point before the snapshot is written, so that a
  snapshot never describes frames that a crash can take away.
- The snapshot is written in full to a temporary file, the temporary file is
  synced, renamed over the snapshot, and the directory is synced where the
  platform supports it. A crash or an error at any point leaves the old
  snapshot, or none; a leftover temporary file is never read and is overwritten
  by the next write.
- A new snapshot is written after every compaction (the old one belongs to the
  old id), when asked, when the log has grown by a configured amount since the
  last one, when the database is closed with `close`, and (best effort) when it
  is dropped, but only if the log has grown by 64 KiB or more since the last
  snapshot: a file that was just opened and written a little has no snapshot.

# The index definitions file

The secondary indexes of a database (the library's `create_index`) are not in
the log: their definitions are in a third file, named after the database file
with `.secondary` appended (`shop.sdb` gives `shop.sdb.secondary`). It holds only
what each index is made of (a name, the fields it reads, whether it is unique
or multikey), never any entries. The entries are built again from the documents
at every open, so an implementation that does not offer secondary indexes can
ignore this file and read the log as specified above; the log has no trace of
the indexes.

Unlike the snapshot, this file is not a cache: the definitions exist nowhere
else. A file that is there and cannot be used is therefore an error and not a
reason to start without indexes (see "When the definitions are used"). The
absence of the file means that there are no indexes.

## Layout

```
+-------------------------------+--------------+
| BSON document (length bytes)  | file CRC (4) |
+-------------------------------+--------------+
```

The file is one BSON document, as in the log, followed by the CRC-32C of every
byte of the document, little-endian. Nothing else is in the file. It is never
larger than 16 MiB (16,777,216 bytes); a larger file is refused before it is
read.

The document has these fields, in this order as written (a reader takes them in
any order, and if a name is repeated the last value counts, as in any BSON
document read into a map; a writer never repeats one):

| Field         | BSON type | Value                                                    |
|---------------|-----------|----------------------------------------------------------|
| `segmentum`   | string    | `"secondary indexes"`                                    |
| `version`     | int32     | `1`                                                      |
| `indexes`     | array     | one document for each index, in no order a reader may rely on; empty if there are none |

Each element of `indexes` is a document with exactly these fields (in this
order as written):

| Field      | BSON type | Value                                                     |
|------------|-----------|-----------------------------------------------------------|
| `name`     | string    | 1 to 128 bytes of UTF-8, with no control character (a code point below U+0020, U+007F, or U+0080 to U+009F); no two indexes have the same name (compared bytewise) |
| `fields`   | array     | one or more strings: the dotted paths of the fields the index reads, in order. A path has no empty part (`a..b`, `.a`, `a.` are refused), no NUL byte, and no path is named twice in one index |
| `unique`   | boolean   | `true` if two documents may not have the same key         |
| `multikey` | boolean   | `true` if an array in the field is indexed element by element; only for an index of one field |

A document written by the reference implementation for an index named `by_email`
on `email`, unique:

```
{ "segmentum": "secondary indexes", "version": 1,
  "indexes": [ { "name": "by_email", "fields": ["email"], "unique": true, "multikey": false } ] }
```

followed by its 4-byte checksum. What the keys of an index are and how they sort
is the library's business (see the README, "Secondary indexes") and is not part
of the file: the definitions say what to build, and a different order or key
encoding would not make a different file.

## When the definitions are used

A reader that builds indexes refuses to open the database, as corrupted data
(and does not modify any file), if any of these holds for the file:

1. it is longer than 16 MiB or shorter than 4 bytes;
2. the CRC-32C of all but its last 4 bytes is not the stored one;
3. the bytes before the checksum are not exactly one well-formed BSON document
   (bytes after the document are refused too);
4. the document has a field other than `segmentum`, `version` and `indexes`,
   or an element of `indexes` has a field other than the four above (a field it
   does not know could change what the indexes are, so it is not skipped);
5. `segmentum` is not the string above, or `version` is not an int32 equal to 1
   (another number is a format this reader does not know);
6. `indexes` is not an array of documents, or an element lacks one of the four
   fields or has one of the wrong type (`unique` and `multikey` are booleans, not
   numbers);
7. a name breaks the rule above, or is used twice;
8. an index has no field, a path breaks the rules above, or `multikey` is true
   with other than one field.

Otherwise the definitions are the elements in order, and the indexes are built
from the documents of the database after the log is open. If the documents break
a unique index (two have the same value), the database does not open, and the
message names the file to delete to open it without indexes. The other files of
the database are not touched.

## Writing

- The definitions are written whenever an index is created or dropped, in full:
  to `shop.sdb.secondary.tmp`, which is synced and then renamed over the
  definitions file, and the directory is synced where the platform supports it.
  A crash or an error at any point leaves the old file or the new one; a
  leftover temporary file is never read and is overwritten by the next write.
- Dropping the last index writes a file with an empty `indexes` array and does
  not delete the file.
- Compaction does not change the definitions: they do not mention offsets or
  the database id, so they stay valid for the new file.
- A backup writes the definitions of the copy beside it, and first removes the
  definitions of an older copy at that name.
