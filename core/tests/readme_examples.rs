//! The programs shown in the README are the files in `core/examples/`, word
//! for word, so that what the README shows is what the compiler checked.

use std::fs;
use std::path::PathBuf;

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_string()
}

#[test]
fn the_programs_in_the_readme_are_the_example_files() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // A packaged copy of the crate has no workspace README next to it.
    let Ok(readme) = fs::read_to_string(manifest.join("../README.md")) else {
        return;
    };
    let readme = normalize(&readme);

    for name in ["quickstart", "batch_usage", "scan_usage"] {
        let path = manifest.join("examples").join(format!("{name}.rs"));
        let source = normalize(&fs::read_to_string(&path).unwrap());
        assert!(
            readme.contains(&source),
            "README.md does not contain examples/{name}.rs word for word"
        );
    }
}
