//! Behaviour that neither the model nor the conformance tools exercise.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use flocon::store::{self, Changes, Error, New, Options, ROOT, Store, check::check};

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
