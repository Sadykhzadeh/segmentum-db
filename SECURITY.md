# Security policy

## What counts as a vulnerability

Segmentum reads files that may have been damaged by a crash, a faulty disk or someone with write access to the directory, so the question is what it does with a bad file. These are security problems:

- A file that makes `Database::open`, `Database::verify`, `Database::verify_file` or a scan hang, or take time that is not linear in the size of the file.
- A file that makes any of them crash: a panic, an abort, an out-of-memory failure from a size the file merely claims, or memory unsafety.
- A file or a sequence of calls after which a read returns data that is not what was committed, without an error. A damaged record must be reported, never returned.
- A way for one `Database` to be opened for writing by two openers at once through the library's own lock file.

These are not, and are described in [GUIDE.md](./GUIDE.md): tampering that recomputes the checksums (the checksums detect accidental damage, not an attacker), the lack of encryption, access to the file by a program that ignores the lock file, and the unsynced writes that can be lost with `set_sync_on_write(false)`.

Please include the smallest file that shows the problem (or the calls that produce it), the version, and what you expected.

## Reporting

Report privately through GitHub's private vulnerability reporting: on the repository page, open the **Security** tab and choose **Report a vulnerability**. Please do not open a public issue or pull request for it.

Reports are handled by the maintainer as time allows. A fix is released as soon as it is ready, and the report is credited unless you prefer otherwise.

## Supported versions

Only the latest released version receives fixes.
