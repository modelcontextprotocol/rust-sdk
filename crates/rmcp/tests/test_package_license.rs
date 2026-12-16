//! The published crates must ship the repository LICENSE (see #1335).
//! `cargo package` only picks up files inside the crate directory, so each
//! crate keeps a LICENSE symlink to the workspace root file.

use std::path::Path;

fn assert_crate_license(crate_dir: &Path) {
    const LICENSE_NAME: &str = "LICENSE";

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let expected = std::fs::read_to_string(root.join(LICENSE_NAME)).expect("root LICENSE");
    let actual = std::fs::read_to_string(crate_dir.join(LICENSE_NAME))
        .unwrap_or_else(|e| panic!("{} has no LICENSE: {e}", crate_dir.display()));
    // Git can check out a symlink as a plain file containing its target.
    assert!(
        actual == expected || actual == format!("../../{LICENSE_NAME}"),
        "{}/{LICENSE_NAME} must match the root license or the symlink target",
        crate_dir.display()
    );
}

#[test]
fn rmcp_crate_ships_license() {
    assert_crate_license(Path::new(env!("CARGO_MANIFEST_DIR")));
}

#[test]
fn rmcp_macros_crate_ships_license() {
    assert_crate_license(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../rmcp-macros"));
}
