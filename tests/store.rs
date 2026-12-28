//! Behaviour that neither the model nor the conformance tools exercise.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use flocon::fuse::Fuse;
use flocon::store::{self, Changes, Error, Ino, New, Options, ROOT, Store, check::check};
use fuse_backend_rs::api::filesystem::{Context, FileSystem};
use rusqlite::params;

struct Image {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn image() -> Image {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("image");
    store::create(&path, 0o755, 0, 0).unwrap();
    Image { _dir: dir, path }
}

fn open(image: &Image) -> Arc<Store> {
    Store::open(&image.path, Options::default()).unwrap()
}

fn close(image: &Image, store: &Store) {
    store.close().unwrap();
    assert_eq!(check(&image.path).unwrap(), Vec::<String>::new());
}

fn file(mode: u32) -> New<'static> {
    New {
        mode: libc::S_IFREG | mode,
        ..New::default()
    }
}

fn errno<T: std::fmt::Debug>(r: store::Result<T>) -> i32 {
    match r.unwrap_err() {
        Error::Errno(n) => n,
        e => panic!("{e}"),
    }
}

fn eventually(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reads are served by other connections than writes. Whatever commits happen
/// in the meantime, a thread must always see what it has just written.
#[test]
fn everyone_sees_their_own_writes() {
    let image = image();
    let store = open(&image);
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                store.sync().unwrap();
            }
        });
        let workers: Vec<_> = (0..6u8)
            .map(|t| {
                let store = &store;
                s.spawn(move || {
                    let name = [b'a' + t];
                    let ino = store.create(ROOT, &name, &file(0o644)).unwrap().ino;
                    let mut buf = Vec::new();
                    for i in 1..1500u32 {
                        store.write_file(ino, 0, &i.to_le_bytes(), false).unwrap();
                        store.read_file(ino, 0, 4, &mut buf).unwrap();
                        assert_eq!(buf, i.to_le_bytes());
                        store
                            .setattr(
                                ino,
                                &Changes {
                                    mtime: Some(i.into()),
                                    ..Changes::default()
                                },
                            )
                            .unwrap();
                        assert_eq!(
                            store.lookup(ROOT, &name).unwrap().unwrap().mtime,
                            i64::from(i)
                        );
                        let listed = store.list(ROOT, 0, 100).unwrap();
                        assert_eq!(
                            listed.iter().find(|e| e.name == name).unwrap().inode.mtime,
                            i64::from(i)
                        );
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
    close(&image, &store);
}

#[test]
fn a_deleted_file_lives_as_long_as_it_is_used() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.hold(ino);
    store.hold(ino);
    store.write_file(ino, 0, &vec![7; 20 << 20], false).unwrap();
    store.unlink(ROOT, b"f").unwrap();
    store.release([(ino, 1)]);
    std::thread::sleep(Duration::from_millis(100));
    let mut buf = Vec::new();
    store.read_file(ino, 10 << 20, 5, &mut buf).unwrap();
    assert_eq!(buf, [7; 5]);
    store.release([(ino, 1)]);
    eventually("the file is still there", || !store.exists(ino).unwrap());
    close(&image, &store);
}

#[test]
fn deleted_files_are_erased_after_a_crash() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.hold(ino);
    store.write_file(ino, 0, &[1; 100_000], false).unwrap();
    store.unlink(ROOT, b"f").unwrap();
    // Closing with the file still in use is what a crash leaves.
    close(&image, &store);
    let store = open(&image);
    eventually("the file is still there", || !store.exists(ino).unwrap());
    close(&image, &store);
}

#[test]
fn an_unnamed_file_can_get_a_name() {
    let image = image();
    let store = open(&image);
    let ino = store.create_unnamed(ROOT, &file(0o600)).unwrap().ino;
    store.write_file(ino, 0, b"hello", false).unwrap();
    assert_eq!(store.link(ino, ROOT, b"f").unwrap().nlink, 1);
    store.release([(ino, 1)]);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(store.lookup(ROOT, b"f").unwrap().unwrap().ino, ino);
    close(&image, &store);
}

#[test]
fn space_goes_back_to_the_host() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"f", &file(0o644)).unwrap();
    let ino = store.lookup(ROOT, b"f").unwrap().unwrap().ino;
    for i in 0..64 {
        store
            .write_file(ino, i << 20, &vec![i as u8 + 1; 1 << 20], false)
            .unwrap();
    }
    let used = store.space().unwrap().0;
    assert!(used > 64 << 20);
    store.unlink(ROOT, b"f").unwrap();
    // Most of it: a quarter of the image may remain free, for later.
    eventually("the image does not shrink", || {
        let (pages, _) = store.space().unwrap();
        pages < 1 << 20
    });
    std::thread::sleep(Duration::from_secs(8));
    close(&image, &store);
    let size = std::fs::metadata(&image.path).unwrap().len();
    assert!(size < 24 << 20, "{size}");
}

#[test]
fn an_image_has_one_user() {
    let image = image();
    let store = open(&image);
    let Err(Error::Image(message)) = Store::open(&image.path, Options::default()) else {
        panic!()
    };
    assert!(message.contains("already in use"), "{message}");
    // It could take changes in progress for damage.
    let Err(Error::Image(message)) = check(&image.path) else {
        panic!()
    };
    assert!(message.contains("already in use"), "{message}");
    close(&image, &store);
    close(&image, &open(&image));
}

/// Each name of an image keeps its own `-wal`. Opened under another name, a crash
/// that left acknowledged data in one `-wal` would lose it. So an image with more
/// than one name is refused by every command that opens it, and the message says
/// why and which name to keep.
#[test]
fn a_hard_linked_image_is_refused_under_every_name() {
    let image = image();
    close(&image, &open(&image));
    let other = image.path.with_file_name("other");
    std::fs::hard_link(&image.path, &other).unwrap();
    let path = image.path.display().to_string();
    let message = refused(Store::open(&image.path, Options::default()).map(|_| ()));
    assert!(
        message.contains(&path) && message.contains("2 hard links"),
        "{message}"
    );
    assert!(message.contains("-wal"), "{message}");
    // Removing a name can throw away the only log that holds recent changes: the
    // advice is to copy, and to leave the originals alone.
    assert!(message.contains("Copy"), "{message}");
    assert!(!message.contains("Remove"), "{message}");
    let message = refused(Store::open(&other, Options::default()).map(|_| ()));
    assert!(message.contains("2 hard links"), "{message}");
    let message = refused(check(&other));
    assert!(message.contains("2 hard links"), "{message}");
    // Once the other name is gone, the image opens again.
    std::fs::remove_file(&other).unwrap();
    close(&image, &open(&image));
}

#[test]
fn other_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    let refusal = || match Store::open(&path, Options::default()) {
        Err(Error::Image(message)) => message,
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("opened"),
    };
    std::fs::write(&path, vec![b'x'; 9000]).unwrap();
    assert!(refusal().contains("not a Flocon image"));
    std::fs::remove_file(&path).unwrap();
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch("create table inode (a); create table link (a); create table block (a);")
        .unwrap();
    drop(old);
    assert!(refusal().contains("Flocon 0.1"));
    // And `mkfs` does not overwrite anything.
    assert!(store::create(&path, 0o755, 0, 0).is_err());
}

#[test]
fn limits() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    let last = store::MAX_SIZE - 1;
    store.write_file(ino, last, b"x", false).unwrap();
    assert_eq!(
        errno(store.write_file(ino, last, b"xy", false)),
        libc::EFBIG
    );
    assert_eq!(
        errno(store.write_file(ino, u64::MAX, b"xy", false)),
        libc::EFBIG
    );
    let size = Some(store::MAX_SIZE + 1);
    assert_eq!(
        errno(store.setattr(
            ino,
            &Changes {
                size,
                ..Changes::default()
            }
        )),
        libc::EFBIG
    );
    let mut buf = Vec::new();
    store.read_file(ino, last - 1, 100, &mut buf).unwrap();
    assert_eq!(buf, b"\0x");
    assert_eq!(
        errno(store.create(ROOT, &[b'n'; 256], &file(0))),
        libc::ENAMETOOLONG
    );
    assert_eq!(errno(store.lookup(ROOT, &[b'n'; 256])), libc::ENAMETOOLONG);
    store.create(ROOT, &[b'n'; 255], &file(0)).unwrap();
    close(&image, &store);
}

/// Gives an inode another number, as an image used for a long time has them. The
/// inode must have no content: its chunks would have to move with it.
fn renumber(image: &Image, from: Ino, to: Ino) {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "update dirent set child = ?1 where child = ?2",
        params![to as i64, from as i64],
    )
    .unwrap();
    conn.execute(
        "update inode set id = ?1 where id = ?2",
        params![to as i64, from as i64],
    )
    .unwrap();
}

/// The highest number is 2^32 - 1. Once it is in use, the next file must still be
/// created, with the lowest number that no file has.
#[test]
fn new_files_take_free_numbers_past_the_last_chunk_id() {
    let image = image();
    let store = open(&image);
    let a = store.create(ROOT, b"a", &file(0o644)).unwrap().ino;
    store.create(ROOT, b"b", &file(0o644)).unwrap();
    let c = store.create(ROOT, b"c", &file(0o644)).unwrap().ino;
    close(&image, &store);
    let last = u32::MAX as Ino;
    renumber(&image, c, last);
    let store = open(&image);
    assert_eq!(store.lookup(ROOT, b"c").unwrap().unwrap().ino, last);
    // The number that c gave up is the lowest free one, and the highest is left alone.
    assert_eq!(store.create(ROOT, b"d", &file(0o644)).unwrap().ino, c);
    assert_eq!(store.create(ROOT, b"e", &file(0o644)).unwrap().ino, c + 1);
    store.write_file(last, 0, b"last", false).unwrap();
    let mut buf = Vec::new();
    store.read_file(last, 0, 4, &mut buf).unwrap();
    assert_eq!(buf, b"last");
    // A number given back by an erased file is taken again.
    store.unlink(ROOT, b"a").unwrap();
    eventually("a is still there", || !store.exists(a).unwrap());
    assert_eq!(store.create(ROOT, b"f", &file(0o644)).unwrap().ino, a);
    close(&image, &store);
}

/// A number that was used by a file with content gives no content to the next file,
/// not even a chunk that an erased file left behind.
#[test]
fn a_reused_number_brings_no_old_content() {
    let image = image();
    let store = open(&image);
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
    store.write_file(old, 0, &[9; 100_000], false).unwrap();
    let c = store.create(ROOT, b"c", &file(0o644)).unwrap().ino;
    close(&image, &store);
    renumber(&image, c, u32::MAX as Ino);
    let store = open(&image);
    store.unlink(ROOT, b"old").unwrap();
    eventually("old is still there", || !store.exists(old).unwrap());
    close(&image, &store);
    // Erasing removes the chunks with the inode. This is what a leftover would look like.
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "insert into chunk values (?1, ?2)",
        params![(old << 31) as i64, vec![9u8; 4096]],
    )
    .unwrap();
    drop(conn);
    let store = open(&image);
    let new = store.create(ROOT, b"new", &file(0o644)).unwrap().ino;
    assert_eq!(new, old);
    assert_eq!(store.getattr(new).unwrap().size, 0);
    let mut buf = Vec::new();
    store.read_file(new, 0, 100_000, &mut buf).unwrap();
    assert!(buf.is_empty());
    close(&image, &store);
}

/// The kernel is told a file's generation with its number. A number given again
/// must come with another generation, so the kernel never mistakes one file for
/// the other.
#[test]
fn a_reused_number_has_another_generation() {
    let image = image();
    let store = open(&image);
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
    let c = store.create(ROOT, b"c", &file(0o644)).unwrap().ino;
    close(&image, &store);
    renumber(&image, c, u32::MAX as Ino);
    let store = open(&image);
    let fuse = Fuse(store.clone());
    let ctx = Context::default();
    let first = fuse.lookup(&ctx, ROOT, c"old").unwrap();
    assert_eq!(first.inode, old);
    fuse.forget(&ctx, first.inode, 1);
    store.unlink(ROOT, b"old").unwrap();
    eventually("old is still there", || !store.exists(old).unwrap());
    store.create(ROOT, b"new", &file(0o644)).unwrap();
    let again = fuse.lookup(&ctx, ROOT, c"new").unwrap();
    assert_eq!(again.inode, old);
    assert_ne!(again.generation, first.generation);
    fuse.forget(&ctx, again.inode, 1);
    close(&image, &store);
}

/// An attribute an erased file left under its number does not show up on the new file.
#[test]
fn a_reused_number_brings_no_old_attributes() {
    let image = image();
    let store = open(&image);
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
    let c = store.create(ROOT, b"c", &file(0o644)).unwrap().ino;
    store
        .setxattr(old, b"user.old", b"stale", store::SetMode::Any, false)
        .unwrap();
    store.unlink(ROOT, b"old").unwrap();
    eventually("old is still there", || !store.exists(old).unwrap());
    close(&image, &store);
    renumber(&image, c, u32::MAX as Ino);
    // This is what a leftover would look like.
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "insert into xattr values (?1, ?2, ?3)",
        params![old as i64, b"user.old".to_vec(), b"stale".to_vec()],
    )
    .unwrap();
    drop(conn);
    let store = open(&image);
    let new = store.create(ROOT, b"new", &file(0o644)).unwrap().ino;
    assert_eq!(new, old);
    store
        .setxattr(new, b"user.new", b"fresh", store::SetMode::Any, false)
        .unwrap();
    assert_eq!(store.listxattr(new).unwrap(), b"user.new\0");
    close(&image, &store);
}

/// Orphans are queued when the store opens, and again when the kernel restarts. A
/// number whose file is erased is given to a new file at once, and the second entry
/// must not erase that file.
///
/// The new file has to be created between two erasures, and the janitor, which takes
/// the writer back at once, sometimes keeps the test out until it has nothing left to
/// do. Such a round proves nothing, so there are several.
#[test]
fn a_queued_erasure_does_not_erase_a_number_given_again() {
    for _ in 0..8 {
        let image = image();
        let store = open(&image);
        store.create(ROOT, b"keep", &file(0o644)).unwrap();
        let first = store.create(ROOT, b"first", &file(0o644)).unwrap().ino;
        let small = store.create(ROOT, b"small", &file(0o644)).unwrap().ino;
        let large = store.create(ROOT, b"large", &file(0o644)).unwrap().ino;
        let top = store.create(ROOT, b"top", &file(0o644)).unwrap().ino;
        // The janitor takes them in the order of their numbers: once the small one is
        // gone, so is the first, and the large one is next, before any second entry.
        // It goes a few chunks at a time, so many tiny chunks keep it busy for long.
        for i in 0..20_000 {
            store
                .write_file(large, i * store::CHUNK as u64, b"x", false)
                .unwrap();
        }
        // Held by the kernel until the crash, so that they are only orphans at the
        // reopening.
        for (name, ino) in [
            (&b"first"[..], first),
            (&b"small"[..], small),
            (&b"large"[..], large),
        ] {
            store.hold(ino);
            store.unlink(ROOT, name).unwrap();
        }
        close(&image, &store);
        renumber(&image, top, u32::MAX as Ino);
        let store = open(&image);
        // The store queued the orphans when it opened. The kernel restarting queues
        // them again.
        store.release_all();
        let start = Instant::now();
        while store.exists(small).unwrap() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "small is still there"
            );
        }
        // The lowest free number is that of the first file: this is the file that a stale
        // entry would erase.
        let new = store.create_unnamed(ROOT, &file(0o600)).unwrap().ino;
        assert_eq!(new, first);
        eventually("large is still there", || !store.exists(large).unwrap());
        // Time for the second entries to come up.
        std::thread::sleep(Duration::from_millis(200));
        assert!(store.exists(new).unwrap(), "the new file was erased");
        store.write_file(new, 0, b"alive", false).unwrap();
        let mut buf = Vec::new();
        store.read_file(new, 0, 5, &mut buf).unwrap();
        assert_eq!(buf, b"alive");
        close(&image, &store);
    }
}

/// `ACCESS` list `u::rwx,u:7:rwx,g::r-x,m::rwx,o::---`, in the format of the kernel.
fn acl() -> Vec<u8> {
    let mut raw = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (1u16, 7u16, !0u32),
        (2, 7, 7),
        (4, 5, !0),
        (16, 7, !0),
        (32, 0, !0),
    ] {
        raw.extend(tag.to_le_bytes());
        raw.extend(perm.to_le_bytes());
        raw.extend(id.to_le_bytes());
    }
    raw
}

#[test]
fn default_acls_replace_the_umask() {
    let image = image();
    let store = open(&image);
    let any = store::SetMode::Any;
    store
        .setxattr(ROOT, b"system.posix_acl_default", &acl(), any, false)
        .unwrap();
    let new = New {
        umask: 0o077,
        ..file(0o664)
    };
    let f = store.create(ROOT, b"f", &new).unwrap();
    assert_eq!(f.mode & 0o7777, 0o660);
    assert!(store.getxattr(f.ino, b"system.posix_acl_access").is_ok());
    // The group bits of the mode are the mask of the list.
    let mode = Some(0o600);
    store
        .setattr(
            f.ino,
            &Changes {
                mode,
                ..Changes::default()
            },
        )
        .unwrap();
    let list = store.getxattr(f.ino, b"system.posix_acl_access").unwrap();
    assert_eq!(list[4 + 3 * 8 + 2], 0);
    let dir = New {
        mode: libc::S_IFDIR | 0o777,
        ..new
    };
    let d = store.create(ROOT, b"d", &dir).unwrap();
    assert_eq!(
        store.getxattr(d.ino, b"system.posix_acl_default").unwrap(),
        acl()
    );
    close(&image, &store);
}

#[test]
fn modified_programs_lose_their_privileges() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o6755)).unwrap().ino;
    let mode = |ino| store.getattr(ino).unwrap().mode & 0o7777;
    store
        .setxattr(
            ino,
            b"security.capability",
            b"caps",
            store::SetMode::Any,
            false,
        )
        .unwrap();
    store.write_file(ino, 0, b"x", false).unwrap();
    assert_eq!(mode(ino), 0o6755, "root may keep the bits");
    assert_eq!(
        errno(store.getxattr(ino, b"security.capability")),
        libc::ENODATA
    );
    store.write_file(ino, 0, b"x", true).unwrap();
    assert_eq!(mode(ino), 0o755);
    close(&image, &store);
}

/// Changes the mode of a path, and gives the old one back when the test ends, so
/// that the temporary directory can be removed.
struct Mode {
    path: PathBuf,
    before: u32,
}

impl Mode {
    fn set(path: &Path, mode: u32) -> Mode {
        let before = std::fs::metadata(path).unwrap().permissions().mode();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        Mode {
            path: path.to_owned(),
            before,
        }
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.before));
    }
}

/// The message of the refusal to open an image.
fn refused<T>(r: store::Result<T>) -> String {
    match r {
        Err(Error::Image(message)) => message,
        Err(e) => panic!("not an image error: {e}"),
        Ok(_) => panic!("opened"),
    }
}

/// Whether the tests run as root: root writes to any directory and reads any
/// file, so the permission tests below only prove what a user can be refused.
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// The `-wal` or `-shm` that SQLite keeps beside an image.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// A file that SQLite cannot open, for any user: a directory where its `-wal`
/// should be. The image is not damaged, so it must not be called foreign, and the
/// message names the file.
#[test]
fn an_image_sqlite_cannot_open_is_not_called_foreign() {
    let image = image();
    close(&image, &open(&image));
    let _ = std::fs::remove_file(beside(&image.path, "-wal"));
    std::fs::create_dir(beside(&image.path, "-wal")).unwrap();
    let path = image.path.display().to_string();
    let message = refused(Store::open(&image.path, Options::default()).map(|_| ()));
    assert!(!message.contains("not a Flocon image"), "{message}");
    assert!(message.contains(&path), "{message}");
    let message = refused(check(&image.path));
    assert!(!message.contains("not a Flocon image"), "{message}");
    assert!(message.contains(&path), "{message}");
}

/// A good image in a directory its user cannot write to. SQLite must create the
/// `-shm` beside the image to read it, and cannot: the image is not damaged, and
/// must not be called foreign. As root the directory is writable, and the image
/// simply opens.
#[test]
fn an_image_in_an_unwritable_directory_is_not_called_foreign() {
    let image = image();
    close(&image, &open(&image));
    // As after a copy of the image: no `-wal` and no `-shm` beside it. A clean
    // close leaves them empty, and an empty `-wal` would let SQLite open the
    // image without creating anything.
    for side in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(beside(&image.path, side));
    }
    let dir = image.path.parent().unwrap();
    let _mode = Mode::set(dir, 0o555);
    if is_root() {
        close(&image, &open(&image));
        return;
    }
    let path = image.path.display().to_string();
    let message = refused(Store::open(&image.path, Options::default()).map(|_| ()));
    assert!(!message.contains("not a Flocon image"), "{message}");
    assert!(
        message.contains(&path) && message.contains("not writable"),
        "{message}"
    );
    let message = refused(check(&image.path));
    assert!(!message.contains("not a Flocon image"), "{message}");
    assert!(
        message.contains(&path) && message.contains("not writable"),
        "{message}"
    );
}

/// A missing image, and one that cannot be read, are refused with their name and
/// the reason of the system, not a bare `os error`. Root reads any file, so as
/// root an image whose mode says unreadable simply opens.
#[test]
fn a_missing_or_unreadable_image_is_named() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing");
    let path = missing.display().to_string();
    let message = refused(Store::open(&missing, Options::default()).map(|_| ()));
    assert!(
        message.contains(&path) && message.contains("No such file"),
        "{message}"
    );
    let message = refused(check(&missing));
    assert!(
        message.contains(&path) && message.contains("No such file"),
        "{message}"
    );

    // An image that is a directory cannot be opened for writing, for any user.
    let directory = dir.path().join("directory");
    std::fs::create_dir(&directory).unwrap();
    let path = directory.display().to_string();
    let message = refused(Store::open(&directory, Options::default()).map(|_| ()));
    assert!(
        message.contains(&path) && message.contains("Is a directory"),
        "{message}"
    );

    let image = image();
    close(&image, &open(&image));
    let _mode = Mode::set(&image.path, 0o000);
    if is_root() {
        close(&image, &open(&image));
        return;
    }
    let path = image.path.display().to_string();
    let message = refused(Store::open(&image.path, Options::default()).map(|_| ()));
    assert!(
        message.contains(&path) && message.contains("Permission denied"),
        "{message}"
    );
    let message = refused(check(&image.path));
    assert!(
        message.contains(&path) && message.contains("Permission denied"),
        "{message}"
    );
}
