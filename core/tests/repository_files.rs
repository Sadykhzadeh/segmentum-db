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

/// The programs shown in the README are the files in `core/examples/`, word
/// for word, so that what the README shows is what the compiler checked.
#[test]
fn the_programs_in_the_readme_are_the_example_files() {
    let manifest = manifest_dir();
    let Ok(readme) = fs::read_to_string(manifest.join("../README.md")) else {
        return;
    };
    let readme = normalize(&readme);

    for name in ["quickstart", "batch_usage", "scan_usage", "feed_usage"] {
        let path = manifest.join("examples").join(format!("{name}.rs"));
        let source = normalize(&fs::read_to_string(&path).unwrap());
        assert!(
            readme.contains(&source),
            "README.md does not contain examples/{name}.rs word for word"
        );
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
