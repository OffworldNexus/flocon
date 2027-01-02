//! Behaviour that neither the model nor the conformance tools exercise.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use flocon::fuse::Fuse;
use flocon::store::{
    self, Changes, Error, Ino, New, Options, ROOT, RenameMode, Store, check::check,
};
use fuse_backend_rs::api::filesystem::{Context, FileSystem};
use rusqlite::params;

/// A unit that the tests cut their writes and offsets by. It is not a size of the
/// store: blocks are cut at `store::BLOCK_SIZE`, and the tests say so where it matters.
const CHUNK: u64 = 64 * 1024;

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

/// Gives an inode another number, as an image used for a long time has them: the
/// rows that name it, and the rows of its content, move with it.
fn renumber(image: &Image, from: Ino, to: Ino) {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    // The rows move one table after the other: a key may not be checked in between.
    conn.execute_batch("pragma foreign_keys = off").unwrap();
    for sql in [
        "update link set child_id = ?1 where child_id = ?2",
        "update block set inode_id = ?1 where inode_id = ?2",
        "update xattr set inode_id = ?1 where inode_id = ?2",
        "update inode set id = ?1 where id = ?2",
    ] {
        conn.execute(sql, params![to as i64, from as i64]).unwrap();
    }
}

/// Makes an image whose next file gets a number above 32 bits. The newest file is
/// given the highest 32-bit number first: it has no content, so nothing moves with it.
fn store_before_wide_number(image: &Image) -> Arc<Store> {
    let store = open(image);
    let dummy = store.create(ROOT, b"dummy", &file(0o644)).unwrap().ino;
    close(image, &store);
    renumber(image, dummy, u32::MAX as Ino);
    open(image)
}

/// The blocks of an inode in the image, in order: first byte, last byte, and the
/// bytes of data (`None` for zeros). The store must be closed: this reads the image.
fn blocks(image: &Image, ino: Ino) -> Vec<(i64, i64, Option<i64>)> {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.prepare(
        "select first_byte, last_byte, length(data) from block where inode_id = ? order by first_byte",
    )
    .unwrap()
    .query_map(params![ino as i64], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// A write of at most one block that overlaps nothing is one block with exactly its
/// range; a longer one is cut at the block size, and each cut is a block of its own.
#[test]
fn a_write_that_overlaps_nothing_is_one_block_of_its_range() {
    let block = store::BLOCK_SIZE as i64;
    let image = image();
    let store = open(&image);
    let f = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    let g = store.create(ROOT, b"g", &file(0o644)).unwrap().ino;
    let h = store.create(ROOT, b"h", &file(0o644)).unwrap().ino;
    store.write_file(f, 5000, &vec![3; 300_000], false).unwrap();
    store
        .write_file(g, 0, &vec![4; store::BLOCK_SIZE], false)
        .unwrap();
    store
        .write_file(h, 7, &vec![5; store::BLOCK_SIZE + 1], false)
        .unwrap();
    close(&image, &store);
    assert_eq!(blocks(&image, f), [(5000, 304_999, Some(300_000))]);
    assert_eq!(blocks(&image, g), [(0, block - 1, Some(block))]);
    assert_eq!(
        blocks(&image, h),
        [
            (7, 7 + block - 1, Some(block)),
            (7 + block, 7 + block, Some(1))
        ]
    );
}

/// A write over bytes that blocks already hold changes them where they lie: no block is
/// added, cut or trimmed, and the bytes held do not change. Two blocks in a row are one
/// run of data, and a write over both is in place too.
#[test]
fn an_overwrite_of_block_data_changes_the_bytes_in_place() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.write_file(ino, 0, &[1; 1000], false).unwrap();
    store.write_file(ino, 1000, &[2; 1000], false).unwrap();
    close(&image, &store);
    let before = blocks(&image, ino);
    assert_eq!(before, [(0, 999, Some(1000)), (1000, 1999, Some(1000))]);
    let store = open(&image);
    let held = store.getattr(ino).unwrap().alloc;
    store.write_file(ino, 900, &[3; 200], false).unwrap(); // across both blocks
    store.write_file(ino, 150, &[4; 50], false).unwrap(); // inside one block
    let after = store.getattr(ino).unwrap().alloc;
    let mut buf = Vec::new();
    store.read_file(ino, 0, 2000, &mut buf).unwrap();
    close(&image, &store);
    assert_eq!(
        blocks(&image, ino),
        before,
        "an overwrite changed the blocks"
    );
    assert_eq!(after, held, "an overwrite changed the bytes held");
    let mut expected = [vec![1u8; 1000], vec![2u8; 1000]].concat();
    expected[150..200].fill(4);
    expected[900..1100].fill(3);
    assert!(
        buf == expected,
        "the overwrites did not land where they were written"
    );
}

/// A block that holds no data (null, which reads as zeros) is not written in place: there
/// is no data to write into. The write cuts it like any other change, and the store keeps
/// working and the image stays sound.
#[test]
fn a_write_over_a_null_block_cuts_it_and_keeps_the_image_sound() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.write_file(ino, 0, &[1; 1000], false).unwrap();
    store.write_file(ino, 2000, &[2; 1000], false).unwrap();
    close(&image, &store);
    // The hole 1000 to 1999 gets a null block: zeros, and no bytes held.
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (?, 1000, 1999, NULL)",
        [ino as i64],
    )
    .unwrap();
    drop(conn);
    let store = open(&image);
    store.write_file(ino, 1500, &[5; 10], false).unwrap();
    let mut buf = Vec::new();
    store.read_file(ino, 0, 3000, &mut buf).unwrap();
    close(&image, &store);
    let mut expected = vec![0u8; 3000];
    expected[..1000].fill(1);
    expected[1500..1510].fill(5);
    expected[2000..].fill(2);
    assert!(
        buf == expected,
        "a write over a null block changed the wrong bytes"
    );
}

/// A block that holds fewer bytes than its range is damage, and `check` reports it. A
/// write past the data of such a block is not written in place: that would write past
/// the end of the data. It is cut, the write lands, the store keeps working, and the
/// report still names the damaged blocks.
#[test]
fn a_write_past_the_data_of_a_short_block_is_cut_and_check_names_it() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    let other = store.create(ROOT, b"g", &file(0o644)).unwrap().ino;
    store.write_file(ino, 4000, &[3; 1000], false).unwrap();
    store.close().unwrap();
    // Block 4000 to 4999 keeps 500 of its 1000 bytes, and the row counts the 500.
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "update block set data = substr(data, 1, 500) where inode_id = ?",
        [ino as i64],
    )
    .unwrap();
    conn.execute(
        "update inode set allocated = allocated - 500 where id = ?",
        [ino as i64],
    )
    .unwrap();
    drop(conn);
    let store = open(&image);
    store
        .write_file(ino, 4600, &[5; 10], false)
        .expect("a write past the data of a short block is cut, not refused");
    let mut buf = Vec::new();
    store.read_file(ino, 4600, 10, &mut buf).unwrap();
    assert_eq!(buf, [5; 10], "the write past the data did not land");
    store.write_file(other, 0, &[7; 5], false).unwrap();
    buf.clear();
    store.read_file(other, 0, 5, &mut buf).unwrap();
    assert_eq!(buf, [7; 5], "the store stopped working after the write");
    store.close().unwrap();
    let report = check(&image.path).unwrap();
    for part in [
        "covers bytes 4000 to 4599, but holds 500 bytes",
        "covers bytes 4610 to 4999, but holds 0 bytes",
    ] {
        assert!(
            report.iter().any(|problem| problem.contains(part)),
            "check does not name the short block ({part}): {report:?}"
        );
    }
}

/// Overlapping writes, truncations and holes leave no block that overlaps another, and
/// the file holds the bytes that the same changes give to a plain array.
#[test]
fn overlapping_changes_leave_no_overlapping_block_and_the_right_bytes() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    let mut model: Vec<u8> = Vec::new();
    fn write(store: &Store, ino: Ino, model: &mut Vec<u8>, at: usize, data: &[u8]) {
        store.write_file(ino, at as u64, data, false).unwrap();
        if model.len() < at + data.len() {
            model.resize(at + data.len(), 0);
        }
        model[at..at + data.len()].copy_from_slice(data);
    }
    write(&store, ino, &mut model, 0, &[1; 1000]);
    write(&store, ino, &mut model, 500, &[2; 1000]);
    write(&store, ino, &mut model, 100, &[3; 50]);
    write(&store, ino, &mut model, 1200, &[4; 10]);
    write(&store, ino, &mut model, 0, &vec![5; store::BLOCK_SIZE + 10]);
    write(&store, ino, &mut model, 900_000, &[6; 300]);
    store
        .fallocate(
            ino,
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            1000,
            1000,
        )
        .unwrap();
    model[1000..2000].fill(0);
    store
        .fallocate(ino, libc::FALLOC_FL_ZERO_RANGE, 1_048_570, 20)
        .unwrap();
    // Without KEEP_SIZE, a zeroed range past the end extends the file.
    model.resize(1_048_590, 0);
    model[1_048_570..1_048_590].fill(0);
    store
        .setattr(
            ino,
            &Changes {
                size: Some(1_048_576),
                ..Changes::default()
            },
        )
        .unwrap();
    model.truncate(1_048_576);
    write(&store, ino, &mut model, 1_048_000, &[7; 2000]);
    let mut buf = Vec::new();
    store.read_file(ino, 0, 1 << 21, &mut buf).unwrap();
    assert_eq!(buf, model);
    store.sync().unwrap();
    close(&image, &store);
    let store = open(&image);
    store.read_file(ino, 0, 1 << 21, &mut buf).unwrap();
    assert_eq!(buf, model);
    close(&image, &store);
}

/// Two writes that touch are one run of data for a seek, whatever block each is in,
/// and a hole is found after a gap between them.
#[test]
fn seeks_see_adjacent_writes_as_one_run() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.write_file(ino, 0, &[1; 100], false).unwrap();
    store.write_file(ino, 100, &[2; 100], false).unwrap();
    let seek = |store: &Store, at: u64, what: store::Seek| store.seek(ino, at, what).unwrap();
    let check_runs = |store: &Store| {
        assert_eq!(seek(store, 0, store::Seek::Data), 0);
        assert_eq!(seek(store, 0, store::Seek::Hole), 200);
        assert_eq!(seek(store, 150, store::Seek::Data), 150);
        assert_eq!(seek(store, 150, store::Seek::Hole), 200);
    };
    check_runs(&store);
    // A gap of 100 bytes, then one more write.
    store.write_file(ino, 300, &[3; 100], false).unwrap();
    assert_eq!(seek(&store, 0, store::Seek::Hole), 200);
    assert_eq!(seek(&store, 200, store::Seek::Data), 300);
    assert_eq!(seek(&store, 250, store::Seek::Data), 300);
    assert_eq!(seek(&store, 300, store::Seek::Hole), 400);
    store.sync().unwrap();
    close(&image, &store);

    let store = open(&image);
    check_runs(&store);
    assert_eq!(seek(&store, 200, store::Seek::Data), 300);
    close(&image, &store);
}

/// The format number of an image, as SQLite holds it.
fn format_of(path: &Path) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

/// A file numbered above 32 bits is created, written, read, renamed, removed and
/// checked like any other, and it may be as large as any other. Nothing in the
/// model depends on the number of a file.
#[test]
fn a_file_numbered_above_32_bits_works_like_any_other() {
    let image = image();
    let store = store_before_wide_number(&image);
    let big = store.create(ROOT, b"big", &file(0o644)).unwrap().ino;
    assert_eq!(big, 1 << 32);
    let chunk = CHUNK;
    let data: Vec<u8> = (0..3 * CHUNK as usize + 100)
        .map(|i| (i % 251) as u8)
        .collect();
    store.write_file(big, 0, &data, false).unwrap();
    // Data after a hole, so that the file is not one block.
    store.write_file(big, 5 * chunk, b"tail", false).unwrap();
    close(&image, &store);
    assert_eq!(format_of(&image.path), 5);
    let store = open(&image);
    let mut buf = Vec::new();
    store.read_file(big, 0, data.len(), &mut buf).unwrap();
    assert_eq!(buf, data);
    store.read_file(big, 5 * chunk, 4, &mut buf).unwrap();
    assert_eq!(buf, b"tail");
    store
        .rename(
            ROOT,
            b"big",
            ROOT,
            b"renamed",
            store::RenameMode::NoReplace,
            (0, 0),
        )
        .unwrap();
    assert_eq!(store.lookup(ROOT, b"renamed").unwrap().unwrap().ino, big);
    assert!(store.lookup(ROOT, b"big").unwrap().is_none());
    assert_eq!(store.seek(big, 0, store::Seek::Data).unwrap(), 0);
    // The data runs to 3 * chunk + 100, then a hole up to the tail at 5 * chunk.
    assert_eq!(
        store.seek(big, 3 * chunk, store::Seek::Data).unwrap(),
        3 * chunk
    );
    assert_eq!(
        store.seek(big, 4 * chunk, store::Seek::Data).unwrap(),
        5 * chunk
    );
    assert_eq!(
        store.seek(big, 3 * chunk, store::Seek::Hole).unwrap(),
        3 * chunk + 100
    );
    store
        .setattr(
            big,
            &Changes {
                size: Some(chunk + 10),
                ..Changes::default()
            },
        )
        .unwrap();
    store.read_file(big, 0, 1 << 20, &mut buf).unwrap();
    assert_eq!(buf, data[..chunk as usize + 10]);
    // The largest file is the same as for any other number, and it is refused past that.
    store
        .setattr(
            big,
            &Changes {
                size: Some(store::MAX_SIZE),
                ..Changes::default()
            },
        )
        .unwrap();
    assert_eq!(
        errno(store.setattr(
            big,
            &Changes {
                size: Some(store::MAX_SIZE + 1),
                ..Changes::default()
            },
        )),
        libc::EFBIG
    );
    store
        .write_file(big, store::MAX_SIZE - 1, b"z", false)
        .unwrap();
    assert_eq!(
        errno(store.write_file(big, store::MAX_SIZE, b"z", false)),
        libc::EFBIG
    );
    store
        .read_file(big, store::MAX_SIZE - 1, 1, &mut buf)
        .unwrap();
    assert_eq!(buf, b"z");
    // Erased with its chunks: the check finds nothing of it left in the image.
    store.unlink(ROOT, b"renamed").unwrap();
    eventually("big is still there", || !store.exists(big).unwrap());
    close(&image, &store);
}

/// The image holds the owner's model, as `migrations/2025-07-05-000001_create_tables/up.sql`
/// at `9bad63d~1` has it, with `inode.allocated` added and one of two identical block
/// indexes dropped. SQLite describes the tables: their columns, keys and indexes.
#[test]
fn the_image_holds_the_owners_model() {
    let image = image();
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    let tables: Vec<String> = conn
        .prepare("select name from sqlite_schema where type = 'table' and name not like 'sqlite_%' order by name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(tables, ["block", "inode", "link", "xattr"]);
    let mut lines = Vec::new();
    let mut keys_all = Vec::new();
    for table in &tables {
        let mut columns = conn
            .prepare(&format!(
                "select name, lower(type), \"notnull\", pk from pragma_table_info('{table}')"
            ))
            .unwrap();
        let columns: Vec<String> = columns
            .query_map([], |r| {
                Ok(format!(
                    "{table}.{} {} notnull={} pk={}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        lines.extend(columns);
        let mut keys = conn
            .prepare(&format!(
                "select \"from\", \"table\", \"to\", on_delete from pragma_foreign_key_list('{table}')"
            ))
            .unwrap();
        let keys: Vec<String> = keys
            .query_map([], |r| {
                Ok(format!(
                    "{table}.{} -> {}.{} on delete {}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        keys_all.extend(keys);
    }
    keys_all.sort();
    lines.extend(keys_all);
    let indexes: Vec<String> = conn
        .prepare(
            "select i.name || ' on ' || i.tbl_name || ' (' || \
             (select group_concat(name, ', ') from pragma_index_info(i.name)) || ')' \
             from sqlite_schema i where i.type = 'index' and i.name not like 'sqlite_%' order by i.name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    lines.extend(indexes);
    assert_eq!(
        lines,
        [
            "block.id integer notnull=1 pk=1",
            "block.inode_id integer notnull=1 pk=0",
            "block.first_byte integer notnull=1 pk=0",
            "block.last_byte integer notnull=1 pk=0",
            "block.data blob notnull=0 pk=0",
            "inode.id integer notnull=1 pk=1",
            "inode.mode integer notnull=1 pk=0",
            "inode.uid integer notnull=1 pk=0",
            "inode.gid integer notnull=1 pk=0",
            "inode.size integer notnull=1 pk=0",
            "inode.allocated integer notnull=1 pk=0",
            "inode.rdev integer notnull=1 pk=0",
            "inode.atime datetime notnull=1 pk=0",
            "inode.mtime datetime notnull=1 pk=0",
            "inode.ctime datetime notnull=1 pk=0",
            "inode.btime datetime notnull=1 pk=0",
            "link.parent_id integer notnull=1 pk=1",
            "link.child_id integer notnull=1 pk=0",
            "link.name text notnull=1 pk=2",
            "xattr.inode_id integer notnull=1 pk=1",
            "xattr.name text notnull=1 pk=2",
            "xattr.value blob notnull=1 pk=0",
            "block.inode_id -> inode.id on delete CASCADE",
            "link.child_id -> inode.id on delete CASCADE",
            "link.parent_id -> inode.id on delete CASCADE",
            "xattr.inode_id -> inode.id on delete CASCADE",
            "idx_block_range on block (inode_id, first_byte, last_byte)",
            "idx_inode_mode on inode (mode)",
            "idx_link_child on link (child_id)",
        ]
    );
    let defaults: Vec<String> = conn
        .prepare(
            "select m.name || '.' || p.name || '=' || p.dflt_value \
             from sqlite_schema m, pragma_table_info(m.name) p \
             where m.type = 'table' and m.name not like 'sqlite_%' and p.dflt_value is not null \
             order by 1",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        defaults,
        ["inode.allocated=0", "inode.rdev=0", "inode.size=0"]
    );
    let refused = conn
        .execute(
            "insert into block (inode_id, first_byte, last_byte, data) values (1, 5, 4, x'00')",
            [],
        )
        .unwrap_err();
    assert!(
        refused.to_string().contains("CHECK constraint failed"),
        "a block that ends before it starts was accepted: {refused}"
    );
}

/// An image of the previous format is refused, without migration: its numbers and
/// its chunks are not those of this version.
#[test]
fn an_image_of_the_previous_format_is_refused() {
    let image = image();
    rusqlite::Connection::open(&image.path)
        .unwrap()
        .pragma_update(None, "user_version", 2)
        .unwrap();
    match Store::open(&image.path, Options::default()) {
        Err(Error::Image(msg)) => assert!(msg.contains("format 2"), "{msg}"),
        other => panic!("an image of format 2 was opened: {:?}", other.err()),
    }
}

/// Opening and reading an image changes nothing in it.
#[test]
fn opening_an_image_changes_nothing_in_it() {
    let image = image();
    let store = open(&image);
    let a = store.create(ROOT, b"a", &file(0o644)).unwrap().ino;
    store.write_file(a, 0, &[3; 200_000], false).unwrap();
    close(&image, &store);
    let before = std::fs::read(&image.path).unwrap();
    let store = open(&image);
    let mut buf = Vec::new();
    store.read_file(a, 0, 200_000, &mut buf).unwrap();
    assert_eq!(buf, vec![3; 200_000]);
    close(&image, &store);
    assert_eq!(
        std::fs::read(&image.path).unwrap(),
        before,
        "opening the image changed it"
    );
}

/// A copy made by `vacuum into`, the backup that docs/durability.md documents, is in
/// rollback-journal mode. The store refuses it, and the message names the command that
/// makes it a log image: the test runs that command as the message gives it, in a
/// shell and in SQLite, on a path with a quote in it. Then the copy opens.
#[test]
fn a_copy_made_by_vacuum_into_opens_only_in_wal_mode() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    close(&image, &store);
    let copy = image.path.with_file_name("it's a copy");
    rusqlite::Connection::open(&image.path)
        .unwrap()
        .execute("vacuum into ?1", [copy.to_str().unwrap()])
        .unwrap();
    let message = match Store::open(&copy, Options::default()) {
        Err(Error::Image(message)) => message,
        other => panic!("a copy in rollback mode was opened: {:?}", other.err()),
    };
    assert!(message.contains("not in WAL mode"), "{message}");
    // `sqlite3 QUOTED 'STATEMENT'`, as the message has it.
    let command = message
        .split("Run `sqlite3 ")
        .nth(1)
        .and_then(|rest| rest.split("`,").next())
        .unwrap_or_else(|| panic!("no command in {message}"));
    let (quoted, statement) = command.rsplit_once(" '").unwrap();
    let statement = statement.trim_end_matches('\'');
    let shown = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("printf %s {quoted}"))
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(shown.stdout).unwrap(),
        copy.to_str().unwrap(),
        "the quoted path is not the copy's path"
    );
    let mode: String = rusqlite::Connection::open(&copy)
        .unwrap()
        .query_row(statement, [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal", "the command in the message: {statement}");
    let store = Store::open(&copy, Options::default()).unwrap();
    let b = store.create(ROOT, b"b", &file(0o644)).unwrap().ino;
    store.write_file(b, 0, &[7; 1000], false).unwrap();
    store.sync().unwrap();
    store.close().unwrap();
    assert_eq!(check(&copy).unwrap(), Vec::<String>::new());
}

/// An image that another SQLite tool put in rollback mode is refused as well.
#[test]
fn an_image_set_to_rollback_mode_by_sql_is_refused() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    close(&image, &store);
    let mode: String = rusqlite::Connection::open(&image.path)
        .unwrap()
        .query_row("pragma journal_mode = delete", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    match Store::open(&image.path, Options::default()) {
        Err(Error::Image(message)) => assert!(message.contains("not in WAL mode"), "{message}"),
        other => panic!("an image in rollback mode was opened: {:?}", other.err()),
    }
}

/// The refusal of an image in rollback mode names no file in its command when the
/// path is not UTF-8: a lossy copy of the path names another file, which `sqlite3`
/// would create empty.
#[test]
fn a_refusal_for_a_path_that_is_not_utf8_names_no_file_in_its_command() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join(std::ffi::OsStr::from_bytes(b"image-\xff"));
    store::create(&path, 0o755, 0, 0).unwrap();
    let mode: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("pragma journal_mode = delete", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    match Store::open(&path, Options::default()) {
        Err(Error::Image(message)) => {
            assert!(message.contains("not in WAL mode"), "{message}");
            assert!(
                !message.contains("sqlite3 '"),
                "the command names a file: {message}"
            );
            assert!(message.contains("`sqlite3`"), "{message}");
        }
        other => panic!("an image in rollback mode was opened: {:?}", other.err()),
    }
}

/// A format number that this version does not read is refused, and the message says
/// which number the image has.
#[test]
fn an_image_of_an_unknown_format_is_refused() {
    let image = image();
    rusqlite::Connection::open(&image.path)
        .unwrap()
        .pragma_update(None, "user_version", 6)
        .unwrap();
    match Store::open(&image.path, Options::default()) {
        Err(Error::Image(msg)) => assert!(msg.contains("format 6"), "{msg}"),
        other => panic!("an image of format 6 was opened: {:?}", other.err()),
    }
}

/// The check reports a block that its file does not have: a block of a file that
/// was erased is a leftover that must not go unnoticed.
#[test]
fn check_reports_a_block_of_a_file_that_does_not_exist() {
    let image = image();
    let store = open(&image);
    close(&image, &store);
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute_batch("pragma foreign_keys = off").unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (999, 0, 65535, x'01')",
        [],
    )
    .unwrap();
    drop(conn);
    let problems = check(&image.path).unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("inode 999") || p.contains("missing row")),
        "a leftover block was not reported: {problems:?}"
    );
}

/// A directory that lost its name holds files that are still named. The check
/// reports the damage, and no mount erases the directory or its files: the
/// cascading deletes of the model would take the names of the files with it.
#[test]
fn a_directory_without_a_name_keeps_its_files() {
    let image = image();
    let store = open(&image);
    let dir = store
        .create(
            ROOT,
            b"d",
            &New {
                mode: libc::S_IFDIR | 0o755,
                ..New::default()
            },
        )
        .unwrap()
        .ino;
    let f = store.create(dir, b"f", &file(0o644)).unwrap().ino;
    store.write_file(f, 0, b"precious", false).unwrap();
    store.close().unwrap();
    rusqlite::Connection::open(&image.path)
        .unwrap()
        .execute("delete from link where child_id = ?", [dir as i64])
        .unwrap();
    let problems = check(&image.path).unwrap();
    assert!(
        problems.iter().any(|p| p.contains("has no name")),
        "the check did not report the directory without a name: {problems:?}"
    );
    for mount in 1..=2 {
        let store = open(&image);
        // Mounts erase orphans at once: a short wait lets a wrong erasure happen.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            store.exists(f).unwrap(),
            "mount {mount} erased a file in a directory with entries"
        );
        let mut buf = Vec::new();
        store.read_file(f, 0, 8, &mut buf).unwrap();
        assert_eq!(buf, b"precious", "mount {mount} lost the data");
        store.close().unwrap();
    }
}

/// `.` of a file is not a directory: its lookup is refused, as `..` is.
#[test]
fn a_dot_lookup_in_a_file_is_refused() {
    let image = image();
    let store = open(&image);
    let f = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    assert_eq!(errno(store.lookup(f, b".")), libc::ENOTDIR);
    assert_eq!(errno(store.lookup(f, b"..")), libc::ENOTDIR);
    close(&image, &store);
}

/// Names and attribute names are `text` in the model. Their bytes are kept as
/// they are, even when they are not UTF-8, and they are found again by them.
#[test]
fn names_are_text_in_the_image_and_keep_their_bytes() {
    let image = image();
    let store = open(&image);
    let name: &[u8] = b"\xff\xfe-name";
    let attribute: &[u8] = b"user.\xff";
    let f = store.create(ROOT, name, &file(0o644)).unwrap().ino;
    store
        .setxattr(f, attribute, b"v", store::SetMode::Any, false)
        .unwrap();
    assert_eq!(store.lookup(ROOT, name).unwrap().map(|i| i.ino), Some(f));
    assert_eq!(store.getxattr(f, attribute).unwrap(), b"v");
    close(&image, &store);
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    let stored: Vec<u8> = conn
        .query_row(
            "select cast(name as blob) from link where child_id = ?",
            [f as i64],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, name);
    let types: Vec<String> = conn
        .prepare("select typeof(name) from link union all select typeof(name) from xattr")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !types.is_empty() && types.iter().all(|t| t == "text"),
        "names are not stored as text: {types:?}"
    );
}

/// SQLite gives a new row the number after the highest one in use, so the newest file
/// that is erased gives its number to the next one. That file holds no old content.
#[test]
fn a_reused_number_brings_no_old_content() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
    store.write_file(old, 0, &[9; 100_000], false).unwrap();
    store.unlink(ROOT, b"old").unwrap();
    eventually("old is still there", || !store.exists(old).unwrap());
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
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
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

/// An attribute of an erased file does not show up on the next file, which takes its number.
#[test]
fn a_reused_number_brings_no_old_attributes() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    let old = store.create(ROOT, b"old", &file(0o644)).unwrap().ino;
    store
        .setxattr(old, b"user.old", b"stale", store::SetMode::Any, false)
        .unwrap();
    store.unlink(ROOT, b"old").unwrap();
    eventually("old is still there", || !store.exists(old).unwrap());
    let new = store.create(ROOT, b"new", &file(0o644)).unwrap().ino;
    assert_eq!(new, old);
    store
        .setxattr(new, b"user.new", b"fresh", store::SetMode::Any, false)
        .unwrap();
    assert_eq!(store.listxattr(new).unwrap(), b"user.new\0");
    close(&image, &store);
}

/// What the three paths that answer with a link count say about `ino`, which is
/// named `name` in `dir`: `getattr`, `lookup` and a listing.
fn link_counts(store: &Store, dir: Ino, name: &[u8], ino: Ino) -> [u32; 3] {
    [
        store.getattr(ino).unwrap().nlink,
        store.lookup(dir, name).unwrap().unwrap().nlink,
        store
            .list(dir, 0, 1000)
            .unwrap()
            .iter()
            .find(|e| e.name == name)
            .unwrap()
            .inode
            .nlink,
    ]
}

/// A directory has two links, its `.` and the `..` of each subdirectory. Each
/// change that adds or removes a subdirectory moves the count, whichever path
/// answers, before and after a commit, and after a restart.
#[test]
fn a_directory_counts_its_subdirectories_through_every_change() {
    let image = image();
    let store = open(&image);
    let dir = New {
        mode: libc::S_IFDIR | 0o755,
        ..New::default()
    };
    let mkdir =
        |store: &Store, parent: Ino, name: &[u8]| store.create(parent, name, &dir).unwrap().ino;
    // Each check runs twice: as the writer sees the change, and after a commit, as
    // the readers see the committed state.
    let check = |store: &Store, expected: &[(Ino, Ino, &[u8], u32)]| {
        for committed in [false, true] {
            if committed {
                store.sync().unwrap();
            }
            for &(parent, ino, name, links) in expected {
                assert_eq!(
                    link_counts(store, parent, name, ino),
                    [links; 3],
                    "{} in {parent}, committed: {committed}",
                    String::from_utf8_lossy(name)
                );
            }
        }
    };
    let root = |links: u32| (ROOT, ROOT, &b"."[..], links);

    let a = mkdir(&store, ROOT, b"a");
    check(&store, &[root(3), (ROOT, a, b"a", 2)]);
    let ax = mkdir(&store, a, b"x");
    check(&store, &[root(3), (ROOT, a, b"a", 3), (a, ax, b"x", 2)]);
    let b = mkdir(&store, ROOT, b"b");
    check(&store, &[root(4), (ROOT, b, b"b", 2)]);
    // Moved to another parent: one less in `a`, one more in `b`.
    store
        .rename(a, b"x", b, b"x", RenameMode::Replace, (0, 0))
        .unwrap();
    check(
        &store,
        &[
            root(4),
            (ROOT, a, b"a", 2),
            (ROOT, b, b"b", 3),
            (b, ax, b"x", 2),
        ],
    );
    mkdir(&store, ROOT, b"c");
    check(&store, &[root(5)]);
    // Moves over an empty directory: the replaced one is gone, the other moves in.
    store
        .rename(b, b"x", ROOT, b"c", RenameMode::Replace, (0, 0))
        .unwrap();
    check(&store, &[root(5), (ROOT, b, b"b", 2), (ROOT, ax, b"c", 2)]);
    let z = mkdir(&store, b, b"z");
    let f = store.create(b, b"f", &file(0o644)).unwrap().ino;
    check(
        &store,
        &[(ROOT, ROOT, b".", 5), (ROOT, b, b"b", 3), (b, z, b"z", 2)],
    );
    // A directory exchanged with a file: the root loses it, `b` gains it.
    store
        .rename(ROOT, b"c", b, b"f", RenameMode::Exchange, (0, 0))
        .unwrap();
    check(
        &store,
        &[
            root(4),
            (ROOT, b, b"b", 4),
            (b, ax, b"f", 2),
            (b, z, b"z", 2),
        ],
    );
    assert_eq!(store.getattr(f).unwrap().nlink, 1);
    // A whiteout keeps the directory it leaves in place of, and adds no directory.
    store
        .rename(ROOT, b"a", ROOT, b"w", RenameMode::Whiteout, (0, 0))
        .unwrap();
    check(&store, &[root(4), (ROOT, a, b"w", 2)]);
    let unnamed = store.create_unnamed(ROOT, &dir).unwrap().ino;
    assert_eq!(store.getattr(unnamed).unwrap().nlink, 0);
    check(&store, &[root(4)]);
    store.rmdir(b, b"z").unwrap();
    check(&store, &[root(4), (ROOT, b, b"b", 3)]);
    store.rmdir(ROOT, b"w").unwrap();
    check(&store, &[root(3), (ROOT, b, b"b", 3)]);
    store.release([(unnamed, 1)]);
    close(&image, &store);

    let store = open(&image);
    check(&store, &[root(3), (ROOT, b, b"b", 3), (b, ax, b"f", 2)]);
    close(&image, &store);
}

/// The bytes a file's blocks hold are what `stat` reports as its allocation. A
/// file's size and allocation move with each write, truncation, hole and deletion,
/// and every path that answers with them must show it at once, before and after
/// each commit, and after a restart.
#[test]
fn a_file_reports_the_bytes_its_blocks_hold_through_every_change() {
    let image = image();
    let store = open(&image);
    let names = |store: &Store, ino: Ino, name: &[u8]| -> [(u64, u64); 3] {
        [
            {
                let i = store.getattr(ino).unwrap();
                (i.size, i.alloc)
            },
            {
                let i = store.lookup(ROOT, name).unwrap().unwrap();
                (i.size, i.alloc)
            },
            {
                let i = store
                    .list(ROOT, 0, 1000)
                    .unwrap()
                    .into_iter()
                    .find(|e| e.name == name)
                    .unwrap()
                    .inode;
                (i.size, i.alloc)
            },
        ]
    };
    let chunk = CHUNK as usize;
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    assert_eq!(names(&store, ino, b"f"), [(0, 0); 3]);
    store
        .write_file(ino, 0, &vec![1; 3 * chunk], false)
        .unwrap();
    assert_eq!(
        names(&store, ino, b"f"),
        [(3 * chunk as u64, 3 * chunk as u64); 3]
    );
    // Read once, so that a later change must find the value again in the store.
    store.sync().unwrap();
    assert_eq!(
        names(&store, ino, b"f"),
        [(3 * chunk as u64, 3 * chunk as u64); 3]
    );
    // A hole: the bytes of its piece are not held any more.
    store
        .fallocate(
            ino,
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            chunk as u64,
            chunk as u64,
        )
        .unwrap();
    assert_eq!(
        names(&store, ino, b"f"),
        [(3 * chunk as u64, 2 * chunk as u64); 3]
    );
    store.sync().unwrap();
    assert_eq!(
        names(&store, ino, b"f"),
        [(3 * chunk as u64, 2 * chunk as u64); 3]
    );
    // Over the hole again, and a shorter file: only what is left is held.
    // The block is what was written, and the zeros before it are a hole.
    store
        .write_file(ino, chunk as u64 + 5, &[2; 10], false)
        .unwrap();
    assert_eq!(
        names(&store, ino, b"f"),
        [(3 * chunk as u64, 2 * chunk as u64 + 10); 3]
    );
    store
        .setattr(
            ino,
            &Changes {
                size: Some(chunk as u64 + 7),
                ..Changes::default()
            },
        )
        .unwrap();
    // The first block, whole, and the two bytes of the second that are left.
    let held = chunk as u64 + 2;
    let size = chunk as u64 + 7;
    assert_eq!(names(&store, ino, b"f"), [(size, held); 3]);
    store.sync().unwrap();
    close(&image, &store);

    let store = open(&image);
    assert_eq!(names(&store, ino, b"f"), [(size, held); 3]);
    store.unlink(ROOT, b"f").unwrap();
    close(&image, &store);
}

/// A listing is in the order names were made, and each chunk resumes where the
/// last one ended, whatever changed in between: entries removed and made again go
/// to the end, and a restart changes nothing.
#[test]
fn a_listing_resumes_in_the_order_names_were_made() {
    let image = image();
    let store = open(&image);
    let names_in = |store: &Store, dir: Ino| -> Vec<Vec<u8>> {
        let mut seen = Vec::new();
        let mut position = 0;
        loop {
            // Few at a time, to go through the resuming code.
            let items = store.list(dir, position, 7).unwrap();
            let Some(last) = items.last() else { break };
            position = last.position;
            seen.extend(items.iter().map(|i| i.name.clone()));
        }
        seen
    };
    let dir = New {
        mode: libc::S_IFDIR | 0o755,
        ..New::default()
    };
    let d = store.create(ROOT, b"d", &dir).unwrap().ino;
    let made: Vec<Vec<u8>> = (0..40u32)
        .map(|i| format!("n{i:03}").into_bytes())
        .collect();
    for name in &made {
        store.create(d, name, &file(0o644)).unwrap();
    }
    let expected = |names: &[Vec<u8>]| {
        let mut all = vec![b".".to_vec(), b"..".to_vec()];
        all.extend(names.iter().cloned());
        all
    };
    assert_eq!(names_in(&store, d), expected(&made));
    store.sync().unwrap();
    assert_eq!(names_in(&store, d), expected(&made));
    // Removed, then made again: the name goes to the end.
    store.unlink(d, &made[3]).unwrap();
    store.create(d, &made[3], &file(0o644)).unwrap();
    let mut moved = made.clone();
    moved.remove(3);
    moved.push(made[3].clone());
    assert_eq!(names_in(&store, d), expected(&moved));
    store.sync().unwrap();
    // Right after the commit, in the same process: a listing remembered before the
    // change must not be used for the new state.
    assert_eq!(names_in(&store, d), expected(&moved));
    close(&image, &store);

    let store = open(&image);
    assert_eq!(names_in(&store, d), expected(&moved));
    close(&image, &store);
}

/// Each thread has a parent of its own, and makes and removes subdirectories in it
/// while the others do the same and a thread commits in a loop. The count of a
/// parent changes only by its thread, so the thread sees it exactly: 3 links with
/// one subdirectory, 2 without, through `getattr` and through `lookup`.
#[test]
fn a_thread_sees_its_own_subdirectories_in_the_count() {
    let image = image();
    let store = open(&image);
    let stop = AtomicBool::new(false);
    let dir = New {
        mode: libc::S_IFDIR | 0o755,
        ..New::default()
    };
    let parents: Vec<Ino> = (0..6u8)
        .map(|t| store.create(ROOT, &[b'p' + t], &dir).unwrap().ino)
        .collect();
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                store.sync().unwrap();
            }
        });
        let workers: Vec<_> = parents
            .iter()
            .enumerate()
            .map(|(t, &parent)| {
                let (store, dir) = (&store, &dir);
                s.spawn(move || {
                    let name = [b'a' + t as u8];
                    let parent_name = [b'p' + t as u8];
                    for _ in 0..200 {
                        store.create(parent, &name, dir).unwrap();
                        assert_eq!(store.getattr(parent).unwrap().nlink, 3);
                        assert_eq!(store.lookup(ROOT, &parent_name).unwrap().unwrap().nlink, 3);
                        store.rmdir(parent, &name).unwrap();
                        assert_eq!(store.getattr(parent).unwrap().nlink, 2);
                        assert_eq!(store.lookup(ROOT, &parent_name).unwrap().unwrap().nlink, 2);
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

/// What `df -i` shows: the files in use, and the numbers a new file can still take.
/// A number is a 64-bit row ID, and SQLite gives a new file the number after the
/// highest one in use, so the numbers left are those above it, up to `i64::MAX`.
/// Freed numbers below the highest are not given again, so they are in neither count.
#[test]
fn statfs_counts_the_files_and_the_numbers_left() {
    let image = image();
    let store = open(&image);
    let fuse = Fuse(store.clone());
    let ctx = Context::default();
    let top = i64::MAX as u64;
    let st = fuse.statfs(&ctx, ROOT).unwrap();
    assert_eq!(
        st.f_files, top,
        "a new image: the root, and every number above 1"
    );
    assert_eq!(st.f_ffree, top - 1);
    assert_eq!(st.f_favail, top - 1);
    let a = store.create(ROOT, b"a", &file(0o644)).unwrap().ino;
    let b = store.create(ROOT, b"b", &file(0o644)).unwrap().ino;
    let st = fuse.statfs(&ctx, ROOT).unwrap();
    assert_eq!(st.f_files, top);
    assert_eq!(
        st.f_files - st.f_ffree,
        3,
        "the root and two files are in use"
    );
    assert_eq!(
        st.f_ffree,
        top - b,
        "the numbers above the highest one in use"
    );
    store.unlink(ROOT, b"b").unwrap();
    eventually("b is still there", || !store.exists(b).unwrap());
    let st = fuse.statfs(&ctx, ROOT).unwrap();
    assert_eq!(st.f_files - st.f_ffree, 2);
    assert_eq!(st.f_ffree, top - a, "the highest in use is a again");
    store.unlink(ROOT, b"a").unwrap();
    eventually("a is still there", || !store.exists(a).unwrap());
    let st = fuse.statfs(&ctx, ROOT).unwrap();
    assert_eq!(st.f_files - st.f_ffree, 1, "only the root is left");
    assert_eq!(st.f_ffree, top - 1, "the highest in use is the root again");
    close(&image, &store);
}

/// The row holds the bytes of a file's blocks, and each change of the blocks changes
/// it in the same transaction. Every path that changes them is checked, and each
/// step is followed by a restart, which runs `check`: it compares the row with the
/// blocks.
#[test]
fn the_row_counts_the_bytes_of_the_blocks_on_every_path() {
    let image = image();
    let store = open(&image);
    let restart = |store: Arc<Store>| {
        close(&image, &store);
        open(&image)
    };
    let alloc = |store: &Store, ino: Ino| store.getattr(ino).unwrap().alloc;
    let chunk = CHUNK;
    let block = store::BLOCK_SIZE as u64;
    let f = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;

    // New blocks, then a write over a block that splits it, and one past the others.
    store.write_file(f, 0, &[1; 100], false).unwrap();
    assert_eq!(alloc(&store, f), 100);
    let store = restart(store);
    assert_eq!(alloc(&store, f), 100);
    store.write_file(f, 100, &[2; 100], false).unwrap();
    store.write_file(f, 10, &[3; 5], false).unwrap();
    // The bytes written over are not counted twice: the block of 100 bytes is cut.
    assert_eq!(alloc(&store, f), 200);
    store.write_file(f, chunk - 10, &[4; 30], false).unwrap();
    assert_eq!(alloc(&store, f), 230);
    // A block after a hole.
    store.write_file(f, 3 * chunk, &[5; 5], false).unwrap();
    assert_eq!(alloc(&store, f), 235);
    let store = restart(store);
    assert_eq!(alloc(&store, f), 235);

    // A hole over the block that ends after it: the block keeps what is before the hole.
    store
        .fallocate(
            f,
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            chunk,
            chunk,
        )
        .unwrap();
    assert_eq!(alloc(&store, f), 215);
    // Zeroing inside a block takes the bytes of the range away, and keeps the rest.
    store
        .fallocate(f, libc::FALLOC_FL_ZERO_RANGE, 10, 20)
        .unwrap();
    assert_eq!(alloc(&store, f), 195);
    // A hole over the last bytes of a block takes them away.
    store
        .fallocate(
            f,
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            chunk - 5,
            5,
        )
        .unwrap();
    assert_eq!(alloc(&store, f), 190);
    let store = restart(store);

    // Truncating inside the last block keeps what is left; growing adds nothing.
    store
        .setattr(
            f,
            &Changes {
                size: Some(3 * chunk + 2),
                ..Changes::default()
            },
        )
        .unwrap();
    assert_eq!(alloc(&store, f), 187);
    store
        .setattr(
            f,
            &Changes {
                size: Some(4 * chunk),
                ..Changes::default()
            },
        )
        .unwrap();
    assert_eq!(alloc(&store, f), 187);

    // A copy holds what it copied, the zeros of the holes included.
    let g = store.create(ROOT, b"g", &file(0o644)).unwrap().ino;
    assert_eq!(store.copy(f, 0, g, 0, 4 * chunk).unwrap(), 4 * chunk);
    assert_eq!(alloc(&store, g), 4 * chunk);
    let store = restart(store);
    assert_eq!(alloc(&store, g), 4 * chunk);

    // A symbolic link holds its target, which is written when it is made.
    let link = New {
        mode: libc::S_IFLNK | 0o777,
        target: b"some/where/else",
        ..New::default()
    };
    let l = store.create(ROOT, b"l", &link).unwrap().ino;
    assert_eq!(alloc(&store, l), 15);

    // A file replaced by a rename is erased in batches, after which its bytes are
    // gone. Its blocks take more than one batch of erasure, so it cannot end in one.
    let big = store.create(ROOT, b"big", &file(0o644)).unwrap().ino;
    store
        .write_file(big, 0, &vec![6; 300 * chunk as usize], false)
        .unwrap();
    assert_eq!(alloc(&store, big), 300 * chunk);
    assert!(300 * chunk > 2 * block);
    store
        .rename(ROOT, b"f", ROOT, b"big", RenameMode::Replace, (0, 0))
        .unwrap();
    assert_eq!(alloc(&store, f), 187);
    eventually("the replaced file is erased", || {
        !store.exists(big).unwrap()
    });
    let store = restart(store);
    assert_eq!(alloc(&store, f), 187);
    close(&image, &store);
}

/// A row that disagrees with the blocks is damage. A change that would make the row
/// negative is refused with an error, not a panic, and it stops the store, as an
/// error after which nothing can be trusted does: the change is never committed, so
/// the image keeps its last committed state. Only the damage is left to see.
#[test]
fn a_damaged_allocation_stops_the_store_with_an_error() {
    type Change = fn(&Store, Ino, u64) -> store::Result<()>;
    let cases: [(i64, &str, Change); 5] = [
        (0, "truncation", |s, ino, _| {
            s.setattr(
                ino,
                &Changes {
                    size: Some(0),
                    ..Changes::default()
                },
            )
            .map(|_| ())
        }),
        (-5, "truncation", |s, ino, _| {
            s.setattr(
                ino,
                &Changes {
                    size: Some(0),
                    ..Changes::default()
                },
            )
            .map(|_| ())
        }),
        (0, "a hole", |s, ino, chunk| {
            s.fallocate(
                ino,
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                chunk,
                chunk,
            )
        }),
        (-5, "growth", |s, ino, chunk| {
            s.write_file(ino, 3 * chunk, &[2; 3], false)
        }),
        // Six bytes would make the damaged row positive: it is refused all the same.
        (-5, "growth that makes the row positive", |s, ino, chunk| {
            s.write_file(ino, 3 * chunk, &[2; 6], false)
        }),
    ];
    let chunk = CHUNK as usize;
    for (damaged, what, change) in cases {
        let image = image();
        let store = open(&image);
        let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
        store
            .write_file(ino, 0, &vec![1; 3 * chunk], false)
            .unwrap();
        close(&image, &store);

        let conn = rusqlite::Connection::open(&image.path).unwrap();
        conn.execute(
            "update inode set allocated = ? where id = ?",
            params![damaged, ino as i64],
        )
        .unwrap();
        drop(conn);

        let store = open(&image);
        let message = match change(&store, ino, chunk as u64) {
            Err(Error::Image(message)) => message,
            other => panic!("{what} of a damaged row was not refused: {:?}", other.err()),
        };
        assert!(message.contains("damaged"), "{what}: {message}");
        assert_eq!(errno(store.write_file(ino, 0, &[2], false)), libc::EIO);
        // A stopped store closes with the same refusal: its threads end, and nothing is committed.
        assert_eq!(errno(store.close()), libc::EIO);
        drop(store);

        let store = open(&image);
        assert_eq!(store.getattr(ino).unwrap().size, 3 * chunk as u64);
        // Closed, not dropped: a store that is only dropped keeps the image in use.
        store.close().unwrap();
        assert_eq!(
            check(&image.path).unwrap(),
            [format!(
                "inode {ino} holds {} bytes in its blocks, but its allocation is {damaged}",
                3 * chunk
            )],
            "{what} was committed"
        );
    }
}

/// Erasing a file whose row is damaged must not fail. The row goes away with the
/// file: a failed erasure would be queued again at every start, and the store would
/// stop at every mount. The store keeps working, and the image checks clean once the
/// file is gone. A file that is damaged in its count, whether too small or negative,
/// can be unlinked and erased: a change of its blocks is refused, its name is not.
#[test]
fn a_damaged_allocation_does_not_stop_the_erasure_of_its_file() {
    let chunk = CHUNK as usize;
    for damaged in [0i64, -5] {
        let image = image();
        let store = open(&image);
        let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
        store
            .write_file(ino, 0, &vec![1; 3 * chunk], false)
            .unwrap();
        close(&image, &store);

        let conn = rusqlite::Connection::open(&image.path).unwrap();
        conn.execute(
            "update inode set allocated = ? where id = ?",
            params![damaged, ino as i64],
        )
        .unwrap();
        drop(conn);

        let store = open(&image);
        store.unlink(ROOT, b"f").unwrap();
        store.sync().unwrap();
        eventually("the unlinked damaged file is erased", || {
            !store.exists(ino).unwrap()
        });
        let g = store.create(ROOT, b"g", &file(0o644)).unwrap().ino;
        store.write_file(g, 0, &[3; 100], false).unwrap();
        close(&image, &store);

        let store = open(&image);
        assert_eq!(store.getattr(g).unwrap().size, 100, "allocated {damaged}");
        store.unlink(ROOT, b"g").unwrap();
        close(&image, &store);
    }
}

/// The rows of the table `inode`, counted by another connection, as the image holds them.
fn rows(image: &Image) -> u64 {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.query_row("select count(*) from inode", [], |r| r.get::<_, i64>(0))
        .unwrap() as u64
}

/// The files `df -i` counts as in use, from `statfs`.
fn in_use(store: &Arc<Store>) -> u64 {
    let st = Fuse(store.clone())
        .statfs(&Context::default(), ROOT)
        .unwrap();
    st.f_files - st.f_ffree
}

/// The count behind `df -i` is kept in memory, not counted in the table at each `statfs`.
/// It must follow the table: a create that is refused leaves it alone, a file deleted while
/// it is held stays counted, and the erasure after the next open takes it away.
#[test]
fn the_count_of_files_follows_the_table() {
    let image = image();
    let store = open(&image);
    store.create(ROOT, b"a", &file(0o644)).unwrap();
    store.create(ROOT, b"b", &file(0o644)).unwrap();
    store.sync().unwrap();
    assert_eq!((in_use(&store), rows(&image)), (3, 3));
    assert_eq!(errno(store.create(ROOT, b"a", &file(0o644))), libc::EEXIST);
    store.sync().unwrap();
    assert_eq!((in_use(&store), rows(&image)), (3, 3));
    store.close().unwrap();
    drop(store);

    let store = open(&image);
    assert_eq!((in_use(&store), rows(&image)), (3, 3), "after a restart");
    let fuse = Fuse(store.clone());
    let held = fuse.lookup(&Context::default(), ROOT, c"a").unwrap().inode;
    store.unlink(ROOT, b"a").unwrap();
    store.sync().unwrap();
    assert_eq!((in_use(&store), rows(&image)), (3, 3), "held: still there");
    drop(fuse);
    store.close().unwrap();
    drop(store);

    let store = open(&image);
    eventually("the file deleted while held is erased", || {
        !store.exists(held).unwrap()
    });
    store.sync().unwrap();
    assert_eq!(
        (in_use(&store), rows(&image)),
        (2, 2),
        "erased after the open"
    );
    close(&image, &store);
}

/// A write at the end of a file is stored as a block of its own, covering exactly its
/// bytes: appends do not merge with the blocks before them, as the engine stored them.
#[test]
fn an_append_is_stored_as_a_block_of_its_own() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.write_file(ino, 0, &[1; 1000], false).unwrap();
    store.write_file(ino, 1000, &[2; 1000], false).unwrap();
    store.write_file(ino, 2000, &[3; 500], false).unwrap();
    close(&image, &store);
    assert_eq!(
        blocks(&image, ino),
        [
            (0, 999, Some(1000)),
            (1000, 1999, Some(1000)),
            (2000, 2499, Some(500)),
        ]
    );
}

/// The bytes of a block that a builder writes: not a repeat of a shorter pattern, so a
/// read at the wrong place is seen.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8)
        .collect()
}

/// A file written with plain SQL, as a builder writes an image: the inode, its name and
/// one block per (first byte, data). Its bytes are counted by the triggers alone.
fn sql_file(path: &Path, size: u64, blocks: &[(u64, &[u8])]) -> Ino {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "insert into inode (mode, uid, gid, size, atime, mtime, ctime, btime) \
         values (?, 0, 0, ?, 0, 0, 0, 0)",
        params![(libc::S_IFREG | 0o644) as i64, size as i64],
    )
    .unwrap();
    let ino = conn.last_insert_rowid();
    conn.execute(
        "insert into link (parent_id, child_id, name) values (1, ?, 'f')",
        [ino],
    )
    .unwrap();
    for (first, data) in blocks {
        conn.execute(
            "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?)",
            params![
                ino,
                *first as i64,
                (*first + data.len() as u64 - 1) as i64,
                *data
            ],
        )
        .unwrap();
    }
    ino as Ino
}

fn allocated_in(path: &Path, ino: Ino) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(
        "select allocated from inode where id = ?",
        [ino as i64],
        |r| r.get(0),
    )
    .unwrap()
}

/// A block of any length, written with SQL, is read as it is: a read in the first
/// megabyte, past it, and across the end of the block.
#[test]
fn a_block_of_any_length_written_with_sql_reads_back() {
    let image = image();
    let len = 3 << 20;
    let data = pattern(len, 1);
    let ino = sql_file(&image.path, len as u64, &[(0, &data)]);
    let store = open(&image);
    for (at, n) in [
        (0usize, 100usize),
        ((1 << 20) - 7, 20),
        (1 << 20, 4096),
        ((2 << 20) + 5, 1000),
        (len - 10, 10),
        (0, len),
    ] {
        let mut buf = Vec::new();
        store.read_file(ino, at as u64, n, &mut buf).unwrap();
        assert_eq!(buf, data[at..at + n], "a read at {at} of {n} bytes");
    }
    close(&image, &store);
    assert_eq!(check(&image.path).unwrap(), Vec::<String>::new());
    assert_eq!(allocated_in(&image.path, ino), len as i64);
}

/// A block written with SQL takes writes, a punch and a truncation like any other: the
/// bytes are the model's, the row counts what is held, and the image checks clean.
#[test]
fn a_block_written_with_sql_takes_writes_a_punch_and_a_truncation() {
    let image = image();
    let len = 2 << 20;
    let mut model = pattern(len, 2);
    let ino = sql_file(&image.path, len as u64, &[(0, &model)]);
    let store = open(&image);
    // Over the bytes the block holds: written in place, so no block is added or cut.
    store
        .write_file(ino, (1 << 20) + 10, &[7; 20], false)
        .unwrap();
    model[(1 << 20) + 10..(1 << 20) + 30].fill(7);
    assert_eq!(blocks(&image, ino).len(), 1);
    // A punch inside the block splits it: the bytes on both sides are kept.
    store
        .fallocate(
            ino,
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            100_000,
            5000,
        )
        .unwrap();
    model[100_000..105_000].fill(0);
    // A truncation cuts the tail.
    store
        .setattr(
            ino,
            &Changes {
                size: Some(1_500_000),
                ..Changes::default()
            },
        )
        .unwrap();
    model.truncate(1_500_000);
    let mut buf = Vec::new();
    store.read_file(ino, 0, len, &mut buf).unwrap();
    assert!(buf == model, "the bytes of the blocks are not the model's");
    assert_eq!(store.getattr(ino).unwrap().alloc, 1_495_000);
    close(&image, &store);
    assert_eq!(
        blocks(&image, ino),
        [
            (0, 99_999, Some(100_000)),
            (105_000, 1_499_999, Some(1_395_000))
        ]
    );
    assert_eq!(allocated_in(&image.path, ino), 1_495_000);
    assert_eq!(check(&image.path).unwrap(), Vec::<String>::new());
}

/// The row counts the bytes of its blocks whatever order the rows come in, and whatever
/// count its writer gave it: the triggers replace the count with the sum.
#[test]
fn allocated_is_the_sum_of_the_blocks_whatever_order_the_rows_come_in() {
    let image = image();
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute_batch("pragma foreign_keys = off").unwrap();
    // Blocks first, then their inode, which gives a count that is wrong.
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (900, 0, 9, zeroblob(10))",
        [],
    )
    .unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (900, 20, 24, NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "insert into inode (id, mode, uid, gid, size, allocated, atime, mtime, ctime, btime) \
         values (900, 33188, 0, 0, 30, 999999, 0, 0, 0, 0)",
        [],
    )
    .unwrap();
    let held = |ino: i64| -> i64 {
        conn.query_row("select allocated from inode where id = ?", [ino], |r| {
            r.get(0)
        })
        .unwrap()
    };
    // Zeros held as null count nothing.
    assert_eq!(held(900), 10);
    // An inode first, with a negative count, then its blocks.
    conn.execute(
        "insert into inode (id, mode, uid, gid, size, allocated, atime, mtime, ctime, btime) \
         values (901, 33188, 0, 0, 30, -7, 0, 0, 0, 0)",
        [],
    )
    .unwrap();
    assert_eq!(held(901), 0);
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) values (901, 0, 3, zeroblob(4))",
        [],
    )
    .unwrap();
    conn.execute(
        "insert into block (inode_id, first_byte, last_byte, data) \
         values (901, 100, 105, x'010203040506')",
        [],
    )
    .unwrap();
    assert_eq!(held(901), 10);
    // A change of a block's bytes, and its removal, follow the same rule.
    conn.execute(
        "update block set data = zeroblob(2), last_byte = 1 where inode_id = 901 and first_byte = 0",
        [],
    )
    .unwrap();
    assert_eq!(held(901), 8);
    conn.execute(
        "delete from block where inode_id = 901 and first_byte = 100",
        [],
    )
    .unwrap();
    assert_eq!(held(901), 2);
}

/// A block may not overlap another of its file, nor start before byte 0, whoever
/// writes it: the insert or the change is refused, and the image keeps its blocks.
#[test]
fn a_block_that_overlaps_another_or_starts_before_byte_zero_is_refused_by_sql() {
    let image = image();
    let one = vec![1u8; 1000];
    let ino = sql_file(&image.path, 1000, &[(0, &one[..])]);
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    let insert = |first: i64, last: i64| {
        conn.execute(
            "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, zeroblob(?))",
            params![ino as i64, first, last, last - first + 1],
        )
    };
    // Touching is not overlapping.
    insert(1000, 1999).unwrap();
    for (first, last) in [(500, 1499), (999, 999), (-5, -1), (1500, 1500)] {
        let message = insert(first, last).unwrap_err().to_string();
        assert!(
            message.contains("overlaps another block"),
            "{first} to {last}: {message}"
        );
    }
    let moved = conn.execute(
        "update block set first_byte = 500, last_byte = 1000 where inode_id = ? and first_byte = 1000",
        [ino as i64],
    );
    assert!(moved.is_err(), "a change into an overlap was not refused");
    assert_eq!(
        blocks(&image, ino),
        [(0, 999, Some(1000)), (1000, 1999, Some(1000))]
    );
}

/// An image without the triggers was made before they existed, and is not mounted.
#[test]
fn an_image_without_the_triggers_is_not_mounted() {
    let image = image();
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute_batch("drop trigger block_held_insert")
        .unwrap();
    drop(conn);
    match Store::open(&image.path, Options::default()) {
        Err(Error::Image(message)) => assert!(message.contains("triggers"), "{message}"),
        Err(e) => panic!("not an image error: {e}"),
        Ok(_) => panic!("an image without its triggers was mounted"),
    }
}

/// A block of a damaged image lies past the end of its file. A write at the end that
/// would overlap it is refused, and the write is lost but nothing else: the image keeps
/// its blocks, and `check` names the one past the end.
#[test]
fn a_write_over_a_damaged_block_past_the_end_is_refused_and_loses_nothing() {
    let image = image();
    let one = vec![1u8; 1000];
    let nine = vec![9u8; 500];
    let ino = sql_file(&image.path, 1000, &[(0, &one[..]), (1500, &nine[..])]);
    let store = open(&image);
    assert!(
        store.write_file(ino, 1000, &[2; 2000], false).is_err(),
        "a write that overlaps damage was not refused"
    );
    assert_eq!(errno(store.close()), libc::EIO);
    // A stopped store keeps the image in use until it is dropped.
    drop(store);
    assert_eq!(
        blocks(&image, ino),
        [(0, 999, Some(1000)), (1500, 1999, Some(500))]
    );
    let report = check(&image.path).unwrap();
    assert!(
        report
            .iter()
            .any(|p| p.contains("at byte 1500 is past the end")),
        "check does not name the block: {report:?}"
    );
}

/// A write at the end that overlaps no block of a damaged image is kept, and the damage
/// stays in the image, named by `check`.
#[test]
fn a_write_at_the_end_keeps_the_damage_past_it_and_check_names_it() {
    let image = image();
    let one = vec![1u8; 1000];
    let nine = vec![9u8; 500];
    let ino = sql_file(&image.path, 1000, &[(0, &one[..]), (1500, &nine[..])]);
    let store = open(&image);
    store.write_file(ino, 1000, &[2; 300], false).unwrap();
    // The image is damaged, so `check` is not clean: `close` cannot be used here.
    store.close().unwrap();
    assert_eq!(
        blocks(&image, ino),
        [
            (0, 999, Some(1000)),
            (1000, 1299, Some(300)),
            (1500, 1999, Some(500)),
        ],
        "the write or the damage is not in the image"
    );
    let report = check(&image.path).unwrap();
    assert!(
        report
            .iter()
            .any(|p| p.contains("at byte 1500 is past the end")),
        "check does not name the block past the end: {report:?}"
    );
}

/// A damaged file, negative in its count, is replaced by a rename over it, and its name
/// is removed: a name is not a change of the blocks, so the damaged file goes, and the
/// image keeps the new name.
#[test]
fn a_damaged_file_is_replaced_by_a_rename_over_it() {
    let image = image();
    let store = open(&image);
    let f = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.write_file(f, 0, &[1; 100], false).unwrap();
    let g = store.create(ROOT, b"g", &file(0o644)).unwrap().ino;
    store.write_file(g, 0, &[2; 50], false).unwrap();
    close(&image, &store);

    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute(
        "update inode set allocated = -5 where id = ?",
        params![f as i64],
    )
    .unwrap();
    drop(conn);

    let store = open(&image);
    store
        .rename(ROOT, b"g", ROOT, b"f", RenameMode::Replace, (0, 0))
        .unwrap();
    store.sync().unwrap();
    eventually("the replaced damaged file is erased", || {
        !store.exists(f).unwrap()
    });
    assert_eq!(store.getattr(g).unwrap().size, 50);
    close(&image, &store);
}

/// Damage that the triggers refuse: two rows of one file that overlap, as an image from a builder
/// that checked nothing may hold. The triggers are saved, dropped for the insert, and put back. A
/// read shows the row that starts later where the two overlap, and a write over those bytes reads
/// back from byte 0, before and after a reopen.
#[test]
fn a_write_over_overlapping_damaged_rows_reads_back_from_byte_0() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.close().unwrap();
    {
        let conn = rusqlite::Connection::open(&image.path).unwrap();
        let triggers: Vec<String> = conn
            .prepare(
                "select sql from sqlite_master where type = 'trigger' and name like 'block_range_%'",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            triggers.len(),
            2,
            "the triggers that keep blocks apart are not all there"
        );
        conn.execute_batch("drop trigger block_range_insert; drop trigger block_range_update;")
            .unwrap();
        for (first, data) in [(0i64, &b"0123456789"[..]), (5, &b"abcdefghij"[..])] {
            conn.execute(
                "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?)",
                params![ino as i64, first, first + 9, data],
            )
            .unwrap();
        }
        conn.execute("update inode set size = 15 where id = ?", [ino as i64])
            .unwrap();
        for sql in &triggers {
            conn.execute_batch(sql).unwrap();
        }
    }
    let store = open(&image);
    let mut buf = Vec::new();
    store.read_file(ino, 0, 15, &mut buf).unwrap();
    assert_eq!(
        buf, b"01234abcdefghij",
        "the later row does not show where two overlap"
    );
    store.write_file(ino, 6, b"XYZ", false).unwrap();
    buf.clear();
    store.read_file(ino, 0, 15, &mut buf).unwrap();
    assert_eq!(
        buf, b"01234aXYZefghij",
        "a write over overlapping rows did not read back"
    );
    store.close().unwrap();

    let store = open(&image);
    buf.clear();
    store.read_file(ino, 0, 15, &mut buf).unwrap();
    assert_eq!(
        buf, b"01234aXYZefghij",
        "the write did not survive a reopen"
    );
    store.close().unwrap();
}

/// A stored row whose range reaches past the largest file is not damage: the triggers accept it,
/// and a read, a seek and a truncation of the file work on it.
#[test]
fn a_row_past_the_largest_file_reads_seeks_and_truncates() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    store.close().unwrap();
    let first = store::MAX_SIZE - 5;
    {
        let conn = rusqlite::Connection::open(&image.path).unwrap();
        conn.execute(
            "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?)",
            params![
                ino as i64,
                first as i64,
                (store::MAX_SIZE + 4) as i64,
                &b"0123456789"[..]
            ],
        )
        .unwrap();
        conn.execute(
            "update inode set size = ? where id = ?",
            params![(store::MAX_SIZE + 5) as i64, ino as i64],
        )
        .unwrap();
    }
    let store = open(&image);
    let mut buf = Vec::new();
    store.read_file(ino, first, 10, &mut buf).unwrap();
    assert_eq!(
        buf, b"0123456789",
        "the row past the largest file does not read"
    );
    buf.clear();
    store
        .read_file(ino, store::MAX_SIZE - 1, 3, &mut buf)
        .unwrap();
    assert_eq!(buf, b"456", "a read that starts inside the row is wrong");
    assert_eq!(
        store.seek(ino, first, store::Seek::Data).unwrap(),
        first,
        "the row past the largest file is not data"
    );
    store
        .setattr(
            ino,
            &Changes {
                size: Some(store::MAX_SIZE - 3),
                ..Changes::default()
            },
        )
        .unwrap();
    buf.clear();
    store.read_file(ino, first, 2, &mut buf).unwrap();
    assert_eq!(buf, b"01", "a truncation did not keep the bytes before it");
    store.close().unwrap();
}

/// Installs a trigger that refuses every write of `mode`. SQLite fires an `update of
/// mode` trigger once for each row whose statement names the column, so a save that
/// names the mode refuses here even when the mode is the one it had. The index on the
/// mode is rewritten by the same statements, which is what the store must avoid.
fn refuse_mode_writes(image: &Image) {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute_batch(
        "create trigger refuse_mode_write after update of mode on inode \
         begin select raise(abort, 'mode written'); end",
    )
    .unwrap();
}

fn allow_mode_writes(image: &Image) {
    let conn = rusqlite::Connection::open(&image.path).unwrap();
    conn.execute_batch("drop trigger refuse_mode_write")
        .unwrap();
}

/// A write that leaves the mode as it is does not write it, and a change of the mode
/// still does: the trigger of `refuse_mode_writes` refuses the chmod, and only lets it
/// through once it is removed.
#[test]
fn a_write_that_keeps_the_mode_does_not_write_it() {
    let image = image();
    let store = open(&image);
    let ino = store.create(ROOT, b"f", &file(0o644)).unwrap().ino;
    close(&image, &store);
    refuse_mode_writes(&image);
    // The witness: a statement that names the column is refused, even when the value is
    // the one it has. Without this, the store's writes below would pass for nothing.
    {
        let conn = rusqlite::Connection::open(&image.path).unwrap();
        for sql in [
            "update inode set mode = mode where id = ?1",
            "update inode set mode = 384 where id = ?1",
        ] {
            let refused = conn.execute(sql, params![ino as i64]).unwrap_err();
            assert!(
                refused.to_string().contains("mode written"),
                "{sql}: {refused}"
            );
        }
    }
    let store = open(&image);
    store.write_file(ino, 0, b"hello", false).unwrap();
    store
        .setattr(
            ino,
            &Changes {
                mtime: Some(5),
                ..Changes::default()
            },
        )
        .unwrap();
    store
        .setattr(
            ino,
            &Changes {
                mode: Some(0o644),
                ..Changes::default()
            },
        )
        .unwrap();
    close(&image, &store);
    allow_mode_writes(&image);
    let store = open(&image);
    store
        .setattr(
            ino,
            &Changes {
                mode: Some(0o600),
                ..Changes::default()
            },
        )
        .unwrap();
    close(&image, &store);
    let store = open(&image);
    assert_eq!(store.getattr(ino).unwrap().mode & 0o7777, 0o600);
    close(&image, &store);
}

/// Every path that changes a mode persists it, though a save no longer writes a mode
/// that did not change: a chmod, the setuid and setgid bits that a write or a chown
/// clears, and the mode an ACL sets. Read back after a reopen, so only what was
/// committed counts.
#[test]
fn every_change_of_mode_persists() {
    let image = image();
    let store = open(&image);
    let chmod = store.create(ROOT, b"chmod", &file(0o644)).unwrap().ino;
    let written = store.create(ROOT, b"written", &file(0o6755)).unwrap().ino;
    let kept = store.create(ROOT, b"kept", &file(0o4755)).unwrap().ino;
    let owned = store.create(ROOT, b"owned", &file(0o4755)).unwrap().ino;
    let acl = store.create(ROOT, b"acl", &file(0o600)).unwrap().ino;
    let dir = store
        .create(
            ROOT,
            b"dir",
            &New {
                mode: libc::S_IFDIR | 0o2775,
                ..New::default()
            },
        )
        .unwrap()
        .ino;
    let sub = store
        .create(
            dir,
            b"sub",
            &New {
                mode: libc::S_IFDIR | 0o755,
                ..New::default()
            },
        )
        .unwrap()
        .ino;
    store
        .setattr(
            chmod,
            &Changes {
                mode: Some(0o640),
                ..Changes::default()
            },
        )
        .unwrap();
    store.write_file(written, 0, b"x", true).unwrap();
    store.write_file(kept, 0, b"x", false).unwrap();
    store
        .setattr(
            owned,
            &Changes {
                uid: Some(1000),
                ..Changes::default()
            },
        )
        .unwrap();
    // A minimal access ACL: owner rw, group r, other none. It is the mode, and nothing is stored.
    let entry = |tag: u16, perm: u16| {
        let mut e = tag.to_le_bytes().to_vec();
        e.extend(perm.to_le_bytes());
        e.extend(u32::MAX.to_le_bytes());
        e
    };
    let mut blob = 2u32.to_le_bytes().to_vec();
    for e in [entry(0x01, 6), entry(0x04, 4), entry(0x20, 0)] {
        blob.extend(e);
    }
    store
        .setxattr(
            acl,
            b"system.posix_acl_access",
            &blob,
            store::SetMode::Any,
            false,
        )
        .unwrap();
    close(&image, &store);

    let store = open(&image);
    let mode = |ino| store.getattr(ino).unwrap().mode & 0o7777;
    assert_eq!(mode(chmod), 0o640, "a chmod did not persist");
    assert_eq!(
        mode(written),
        0o755,
        "a write did not clear setuid and setgid"
    );
    assert_eq!(mode(kept), 0o4755, "a write that keeps setuid lost it");
    assert_eq!(mode(owned), 0o755, "a chown did not clear setuid");
    assert_eq!(store.getattr(owned).unwrap().uid, 1000);
    assert_eq!(mode(acl), 0o640, "an ACL did not persist its mode");
    assert_eq!(mode(sub), 0o2755, "a directory did not inherit setgid");
    close(&image, &store);
}
