//! The command line, as a person meets it: what is printed when an image cannot
//! be opened.

use std::process::Command;

/// Every command that opens an image names it when the image is missing.
#[test]
fn a_missing_image_is_named() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing.flocon");
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let image = missing.to_str().unwrap();
    let mount_point = mount_point.to_str().unwrap();
    let commands: [&[&str]; 2] = [&["mount", image, mount_point], &["check", image]];
    for args in commands {
        let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains(image) && stderr.contains("No such file"),
            "{args:?}: {stderr}"
        );
    }
}
