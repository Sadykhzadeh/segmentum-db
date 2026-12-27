//! Checks on the files of the repository that the library's behaviour does not
//! depend on but that its readers do.
//!
//! The workspace files are next to the package in a checkout and absent from a
//! packaged copy of the crate, so the checks do nothing there.

use std::fs;
use std::path::PathBuf;

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_string()
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The programs shown in the README and in GUIDE.md are the files in
/// `core/examples/`, word for word, so that what they show is what the
/// compiler checked.
#[test]
fn the_programs_in_the_documents_are_the_example_files() {
    let manifest = manifest_dir();
    for (document, names) in [
        ("README.md", &["first_steps"][..]),
        (
            "GUIDE.md",
            &["quickstart", "batch_usage", "scan_usage", "feed_usage"],
        ),
    ] {
        let Ok(text) = fs::read_to_string(manifest.join("..").join(document)) else {
            return;
        };
        let text = normalize(&text);
        for name in names {
            let path = manifest.join("examples").join(format!("{name}.rs"));
            let source = normalize(&fs::read_to_string(&path).unwrap());
            assert!(
                text.contains(&source),
                "{document} does not contain examples/{name}.rs word for word"
            );
        }
    }
}

/// Each package carries its own copy of the licence, because a file outside
/// the package directory is not published with it.
#[test]
fn the_packages_carry_a_copy_of_the_licence() {
    let manifest = manifest_dir();
    let Ok(licence) = fs::read_to_string(manifest.join("../LICENSE")) else {
        return;
    };
    for copy in ["LICENSE", "../cli/LICENSE"] {
        let text = fs::read_to_string(manifest.join(copy)).unwrap();
        assert_eq!(
            normalize(&text),
            normalize(&licence),
            "{copy} differs from LICENSE"
        );
    }
}
