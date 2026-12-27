<!-- What the change does and why. For anything larger than a fix, link the issue where it was agreed. -->

Checklist ([CONTRIBUTING.md](https://github.com/Sadykhzadeh/segmentum-db/blob/master/CONTRIBUTING.md) has the details):

- [ ] A bug fix has a test that fails without the fix; a new behaviour has tests for it and its edges.
- [ ] A line in `CHANGELOG.md` under "Unreleased".
- [ ] Public items are documented, and the README and GUIDE.md still say what the code does.
- [ ] No new dependency, or the reason for it is above.
- [ ] Anything written to disk changed FORMAT.md first.
- [ ] `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked -- -D warnings` and `cargo test --all --locked` pass.
