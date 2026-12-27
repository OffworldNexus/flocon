//! `check` is for diagnosis, on images that may be damaged. It must not write to
//! them: what is in the `-wal` of a killed process may be the only copy of the
//! data, and SQLite would copy it into the image when it closes.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use flocon::store::{self, Error, Options, ROOT, Store, check::check};

/// Set only in the child process of `image_with_changes_in_the_wal`: it holds
/// the path of the image to write to.
const CHILD_IMAGE: &str = "FLOCON_CHECK_TEST_IMAGE";

fn wal_of(image: &Path) -> PathBuf {
    let mut wal = image.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn shm_of(image: &Path) -> PathBuf {
    let mut shm = image.as_os_str().to_owned();
    shm.push("-shm");
    PathBuf::from(shm)
}

fn set_mode(file: &Path, mode: u32) {
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// An image, and a `-wal` with changes in it that a killed process left behind.
/// The image itself is sound; only the `-wal` says that the root stores 5 bytes.
fn image_with_changes_in_the_wal() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
    // A child process, so that the changes are made by a process that dies with
    // them in its -wal, and never closes the image.
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "killed_while_writing", "--nocapture"])
        .env(CHILD_IMAGE, &path)
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    let wal = std::fs::metadata(wal_of(&path)).expect("no -wal was left");
    assert!(wal.len() > 0, "the changes were not left in the -wal");
    (dir, path)
}

/// Not a test when run by the harness: it only writes when `image_with_changes_in_the_wal` runs it.
#[test]
fn killed_while_writing() {
    let Some(image) = std::env::var_os(CHILD_IMAGE) else {
        return;
    };
    let conn = rusqlite::Connection::open(&image).unwrap();
    conn.execute_batch("pragma wal_autocheckpoint = 0").unwrap();
    conn.execute(&format!("update inode set alloc = 5 where id = {ROOT}"), [])
        .unwrap();
    // No close, no checkpoint: this is what a crash leaves.
    // SAFETY: sends a signal to this process only.
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    unreachable!("the process was killed");
}

#[test]
fn check_sees_what_is_in_the_wal() {
    let (_dir, path) = image_with_changes_in_the_wal();
    assert_eq!(
        check(&path).unwrap(),
        vec![format!("inode {ROOT} says it stores 5 bytes instead of 0")]
    );
}

/// A damaged image is often one that cannot be written any more.
#[test]
fn check_works_on_files_it_cannot_write() {
    let (_dir, path) = image_with_changes_in_the_wal();
    for file in [path.clone(), wal_of(&path)] {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    assert_eq!(check(&path).unwrap().len(), 1);
}

/// `check` on a write-protected image leaves a write-protected `-wal` and `-shm`
/// beside it. Making only the image writable must not let a mount start and then
/// refuse every write: it is refused at once, and the message names the file.
/// Once the `-wal` and `-shm` are writable too, the image mounts, as the docs say.
#[test]
fn a_write_protected_wal_left_by_check_stops_the_mount() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    set_mode(&path, 0o444);
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
    assert_eq!(
        std::fs::metadata(shm_of(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444,
        "check did not leave a write-protected -shm: the scenario is not reproduced"
    );
    set_mode(&path, 0o644);
    let Err(Error::Image(message)) = Store::open(&path, Options::default()) else {
        panic!("a mount started on a -wal it cannot write")
    };
    assert!(message.contains("-wal"), "{message}");
    for file in [wal_of(&path), shm_of(&path)] {
        set_mode(&file, 0o644);
    }
    Store::open(&path, Options::default())
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
}

#[test]
fn check_changes_neither_the_image_nor_the_wal() {
    let (_dir, path) = image_with_changes_in_the_wal();
    let wal = wal_of(&path);
    let image_before = std::fs::read(&path).unwrap();
    let wal_before = std::fs::read(&wal).unwrap();
    check(&path).unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        image_before,
        "the image changed"
    );
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "the -wal changed");
    // Still there, for the next time: a second check sees the same.
    assert_eq!(check(&path).unwrap().len(), 1);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        image_before,
        "the image changed"
    );
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "the -wal changed");
}
