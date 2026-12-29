//! The command line, as a person meets it: what is printed when an image cannot
//! be opened, or when a mount cannot be made, and whether the output has colour.
//! How a mount stops is in `tests/full_disk.rs`: it needs `/dev/fuse`.

use std::path::Path;
use std::process::{Command, Output};

/// `flocon mount` on a new image, with `PATH` set to `path`.
fn mount_with_path(dir: &Path, mount_point: &Path, path: &Path) -> Output {
    let image = dir.join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("mount")
        .arg(&image)
        .arg(mount_point)
        .env("PATH", path)
        .output()
        .unwrap()
}

/// A mount that needs `fusermount3` names it when the program is not installed.
/// Root mounts without it, so there is nothing to prove for root.
#[test]
fn a_missing_fusermount_is_named() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root mounts without fusermount3");
        return;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let no_programs = dir.path().join("bin");
    std::fs::create_dir(&no_programs).unwrap();
    let out = mount_with_path(dir.path(), &mount_point, &no_programs);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "mount succeeded: {stderr}");
    assert!(stderr.contains("fusermount3"), "{stderr}");
    assert!(!stderr.contains("descriptor I/O error"), "{stderr}");
}

/// A missing mount point is still reported as itself, not as a missing program.
#[test]
fn a_missing_mount_point_is_not_blamed_on_fusermount() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mount_point = dir.path().join("missing");
    let no_programs = dir.path().join("bin");
    std::fs::create_dir(&no_programs).unwrap();
    let out = mount_with_path(dir.path(), &mount_point, &no_programs);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "mount succeeded: {stderr}");
    assert!(stderr.contains("invalid mountpoint"), "{stderr}");
    assert!(!stderr.contains("fusermount3"), "{stderr}");
}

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

/// Output that is not a terminal is plain text: a file or a pipe gets no colour codes.
#[test]
fn output_that_is_not_a_terminal_has_no_colour_codes() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing.flocon");
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    // NO_COLOR is removed: it would turn colour off whatever the program does.
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("mount")
        .arg(&missing)
        .arg(&mount_point)
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("No such file"), "{stderr}");
    assert!(
        !stderr.contains('\u{1b}'),
        "colour codes in output that is not a terminal: {stderr:?}"
    );
}
