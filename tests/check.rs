//! `check` is for diagnosis, on images that may be damaged. It must not write to
//! them: what is in the `-wal` of a killed process may be the only copy of the
//! data, and SQLite would copy it into the image when it closes.

use std::os::unix::ffi::OsStrExt;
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
/// The image itself is sound; only the `-wal` gives the root a block of 5 bytes.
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
    // The root is empty: a block of it lies past its end. The triggers of the image
    // count its bytes in the row, so the one problem left is that the block lies past
    // the end.
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (?, 0, 4, zeroblob(5))",
        [ROOT as i64],
    )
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
        vec![format!("a block of inode {ROOT} at byte 0 is past the end")]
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

/// Root writes to any file whatever its mode, so nothing is refused for a mode.
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn mode_of(file: &Path) -> u32 {
    std::fs::metadata(file).unwrap().permissions().mode() & 0o777
}

/// The message of the refusal to mount `path`.
fn refused(path: &Path) -> String {
    match Store::open(path, Options::default()) {
        Err(Error::Image(message)) => message,
        Err(e) => panic!("not an image error: {e}"),
        Ok(_) => panic!("a mount started on a file it cannot write"),
    }
}

/// An image that `check` ran on while it was write-protected, which leaves a
/// write-protected `-wal` and `-shm` beside it. The image is writable again only
/// when a test says so.
fn checked_write_protected_image() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    set_mode(&path, 0o444);
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
    assert_eq!(
        mode_of(&wal_of(&path)),
        0o444,
        "check did not leave a write-protected -wal: the scenario is not reproduced"
    );
    assert_eq!(
        mode_of(&shm_of(&path)),
        0o444,
        "check did not leave a write-protected -shm: the scenario is not reproduced"
    );
    (dir, path)
}

/// `check` on a write-protected image leaves a write-protected `-wal` and `-shm`
/// beside it. Making only the image writable must not let a mount start and then
/// refuse every write: it is refused at once, and the message names the file that
/// is still write-protected. Once both are writable, the image mounts, as the
/// docs say.
#[test]
fn a_write_protected_wal_or_shm_left_by_check_stops_the_mount() {
    let (_dir, path) = checked_write_protected_image();
    set_mode(&path, 0o644);
    if is_root() {
        Store::open(&path, Options::default())
            .unwrap()
            .close()
            .unwrap();
        return;
    }
    let message = refused(&path);
    assert!(message.contains("-wal is write-protected"), "{message}");
    set_mode(&wal_of(&path), 0o644);
    let message = refused(&path);
    assert!(message.contains("-shm is write-protected"), "{message}");
    set_mode(&shm_of(&path), 0o644);
    Store::open(&path, Options::default())
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
}

/// SQLite keeps the `-wal` and `-shm` beside the file a symbolic link points to,
/// so the refusal must look there, not beside the link.
#[test]
fn a_write_protected_wal_is_found_through_a_symbolic_link() {
    let (dir, path) = checked_write_protected_image();
    set_mode(&path, 0o644);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    if is_root() {
        Store::open(&link, Options::default())
            .unwrap()
            .close()
            .unwrap();
        return;
    }
    let target_wal = wal_of(&std::fs::canonicalize(&path).unwrap());
    let message = refused(&link);
    assert!(
        message.contains(&target_wal.display().to_string()),
        "{message}"
    );
    for file in [wal_of(&path), shm_of(&path)] {
        set_mode(&file, 0o644);
    }
    Store::open(&link, Options::default())
        .unwrap()
        .close()
        .unwrap();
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

/// Puts an image in another journal mode, as another SQLite tool does. The connection
/// is closed before `check` runs.
fn set_journal_mode(path: &Path, mode: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let set: String = conn
        .query_row(&format!("pragma journal_mode = {mode}"), [], |r| r.get(0))
        .unwrap();
    assert_eq!(set, mode, "the image did not change its journal mode");
}

/// An image in rollback-journal mode is refused by `mount`, so `check` reports it as a
/// problem and fails: a clean check must mean that the image can be mounted.
#[test]
fn check_reports_an_image_that_is_not_in_wal_mode() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    set_journal_mode(&path, "delete");
    let problems = check(&path).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("is not in WAL mode (its journal_mode is delete)")),
        "the journal mode was not reported: {problems:?}"
    );
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("check")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "check passed an image in rollback mode"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("is not in WAL mode"), "{stdout}");
}

/// A path that is not UTF-8 cannot be written in a shell command as it is. The
/// command then names no file: a lossy copy of the path names another file, which
/// `sqlite3` would create empty.
#[test]
fn check_names_no_file_in_the_command_for_a_path_that_is_not_utf8() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join(std::ffi::OsStr::from_bytes(b"image-\xff"));
    store::create(&path, 0o755, 0, 0).unwrap();
    set_journal_mode(&path, "delete");
    let problems = check(&path).unwrap();
    let message = problems
        .iter()
        .find(|p| p.contains("not in WAL mode"))
        .unwrap_or_else(|| panic!("the journal mode was not reported: {problems:?}"));
    assert!(
        !message.contains("sqlite3 '"),
        "the command names a file: {message}"
    );
    assert!(message.contains("`sqlite3`"), "{message}");
}

/// The blocks of a file never overlap. A block that overlaps another is reported,
/// even when the rows are written by something other than the store.
#[test]
fn overlapping_blocks_are_reported() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    let s = Store::open(&path, Options::default()).unwrap();
    let file = store::New {
        mode: libc::S_IFREG | 0o644,
        ..store::New::default()
    };
    let ino = s.create(ROOT, b"f", &file).unwrap().ino;
    s.write_file(ino, 0, &[1; 1000], false).unwrap();
    s.close().unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());

    // The trigger that refuses an overlap is dropped: this damage is made as something
    // outside Flocon would make it. The bytes 500 to 999 are held twice, and the row
    // counts both, as the triggers do; the size agrees with the blocks.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("drop trigger block_range_insert")
        .unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (?, 500, 1499, zeroblob(1000))",
        [ino as i64],
    )
    .unwrap();
    conn.execute("update inode set size = 1500 where id = ?", [ino as i64])
        .unwrap();
    drop(conn);
    let problems = without_the_trigger_lines(check(&path).unwrap());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("overlap") && problems[0].contains(&format!("inode {ino}")),
        "{problems:?}"
    );
}

/// A block lies within the file, from byte 0: one that starts before it is reported.
#[test]
fn a_block_before_byte_zero_is_reported() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    let s = Store::open(&path, Options::default()).unwrap();
    let file = store::New {
        mode: libc::S_IFREG | 0o644,
        ..store::New::default()
    };
    let ino = s.create(ROOT, b"f", &file).unwrap().ino;
    s.write_file(ino, 0, &[1; 10], false).unwrap();
    s.close().unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());

    // Bytes -5 to 4: ten bytes, held and counted, but before the start of the file. The
    // trigger that refuses it is dropped, as outside damage would be made.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("drop trigger block_range_insert")
        .unwrap();
    conn.execute("delete from block where inode_id = ?", [ino as i64])
        .unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (?, -5, 4, zeroblob(10))",
        [ino as i64],
    )
    .unwrap();
    drop(conn);
    let problems = without_the_trigger_lines(check(&path).unwrap());
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("before byte 0") && problems[0].contains(&format!("inode {ino}")),
        "{problems:?}"
    );
}

/// A file's row holds the bytes its blocks hold, and `check` compares the two: a
/// value that is out of step with the blocks is damage, and is said so.
#[test]
fn an_allocation_that_differs_from_the_blocks_is_reported() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    let s = Store::open(&path, Options::default()).unwrap();
    let file = store::New {
        mode: libc::S_IFREG | 0o644,
        ..store::New::default()
    };
    let ino = s.create(ROOT, b"f", &file).unwrap().ino;
    s.write_file(ino, 0, &[1; 1000], false).unwrap();
    s.close().unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "update inode set allocated = allocated + 1 where id = ?",
        [ino as i64],
    )
    .unwrap();
    drop(conn);
    let problems = check(&path).unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains(&format!("inode {ino}")) && problems[0].contains("1001"),
        "{problems:?}"
    );
}

/// An image with one file of 1000 bytes in one block, made by the store.
fn image_with_a_file() -> (tempfile::TempDir, PathBuf, i64) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    let s = Store::open(&path, Options::default()).unwrap();
    let file = store::New {
        mode: libc::S_IFREG | 0o644,
        ..store::New::default()
    };
    let ino = s.create(ROOT, b"f", &file).unwrap().ino;
    s.write_file(ino, 0, &[1; 1000], false).unwrap();
    s.close().unwrap();
    assert_eq!(check(&path).unwrap(), Vec::<String>::new());
    (dir, path, ino as i64)
}

/// An image without one of the triggers of its schema is reported: the rule it keeps is
/// not kept by it.
#[test]
fn a_missing_trigger_is_reported() {
    let (_dir, path, _) = image_with_a_file();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("drop trigger block_held_insert")
        .unwrap();
    drop(conn);
    let problems = check(&path).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("has no trigger block_held_insert")),
        "{problems:?}"
    );
}

/// A block row that `insert or replace` writes over an existing one is not deleted
/// through the triggers unless `recursive_triggers` is on: the bytes of the old row stay
/// counted, and `check` reports the count too high. With the pragma on, the count holds.
#[test]
fn replacing_a_block_row_leaves_the_count_too_high_unless_recursive_triggers_are_on() {
    for recursive in [false, true] {
        let (_dir, path, ino) = image_with_a_file();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(if recursive {
            "pragma recursive_triggers = on"
        } else {
            "pragma recursive_triggers = off"
        })
        .unwrap();
        let id: i64 = conn
            .query_row("select id from block where inode_id = ?", [ino], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "insert or replace into block (id, inode_id, first_byte, last_byte, data) \
             values (?, ?, 0, 499, zeroblob(500))",
            rusqlite::params![id, ino],
        )
        .unwrap();
        drop(conn);
        let problems = check(&path).unwrap();
        if recursive {
            assert_eq!(problems, Vec::<String>::new(), "recursive_triggers is on");
        } else {
            assert_eq!(
                problems,
                [format!(
                    "inode {ino} holds 500 bytes in its blocks, but its allocation is 1500"
                )],
                "a replaced block row was not counted out"
            );
        }
    }
}

/// `update or replace` that moves a block onto the id of another block deletes that row
/// without its delete trigger, as `insert or replace` does: `check` reports the count.
#[test]
fn updating_a_block_row_over_another_leaves_the_count_too_high() {
    let (_dir, path, ino) = image_with_a_file();
    let conn = rusqlite::Connection::open(&path).unwrap();
    // A block of 500 bytes, at 2000, in a file that is long enough to hold it.
    conn.execute("update inode set size = 2500 where id = ?", [ino])
        .unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (?, 2000, 2499, zeroblob(500))",
        [ino],
    )
    .unwrap();
    let (first, second): (i64, i64) = {
        let mut q = conn
            .prepare("select id from block where inode_id = ? order by first_byte")
            .unwrap();
        let ids: Vec<i64> = q
            .query_map([ino], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (ids[0], ids[1])
    };
    conn.execute(
        "update or replace block set id = ? where id = ?",
        rusqlite::params![first, second],
    )
    .unwrap();
    drop(conn);
    let problems = check(&path).unwrap();
    assert_eq!(
        problems,
        [format!(
            "inode {ino} holds 500 bytes in its blocks, but its allocation is 1500"
        )],
        "an update over a block row was not counted out"
    );
}

/// The two tests above drop the trigger that refuses an overlap, to make damage: the
/// line that says the trigger is missing is not what they check.
fn without_the_trigger_lines(problems: Vec<String>) -> Vec<String> {
    problems
        .into_iter()
        .filter(|p| !p.contains("has no trigger"))
        .collect()
}
