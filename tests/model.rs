//! Runs random operations on the store and on a naive model of a filesystem, and
//! expects the same answers and the same files.

#![allow(clippy::map_entry)] // The entry is only known after the store answers.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use flocon::store::{
    self, Changes, Error, Ino, New, Options, ROOT, RenameMode, Seek, Store, check::check,
};
use proptest::prelude::*;

/// A unit of the offsets below: not a size of the store, only a spacing of places.
const CHUNK: u64 = 64 * 1024;
/// The block size: writes around it are cut, and blocks end and start around it.
const BLOCK: u64 = store::BLOCK_SIZE as u64;

#[derive(Clone, Debug)]
enum Op {
    File(usize, u8),
    Dir(usize, u8),
    Symlink(usize, u8, Vec<u8>),
    Unlink(usize, u8),
    Rmdir(usize, u8),
    Link(usize, usize, u8),
    Rename(usize, u8, usize, u8, u8),
    Write(usize, u64, usize, u8),
    Truncate(usize, u64),
    Fallocate(usize, i32, u64, u64),
    Copy(usize, u64, usize, u64, u64),
    Read(usize, u64, usize),
    Seek(usize, u64, bool),
    Xattr(usize, u8, Option<Vec<u8>>),
    Sync,
    Reopen,
    Crash(u64),
}

/// Positions around the places where something changes.
fn offset() -> impl Strategy<Value = u64> {
    let edge = (0..5u64, -3..4i64).prop_map(|(c, d)| (c * CHUNK).saturating_add_signed(d));
    let block = (0..3u64, -3..4i64).prop_map(|(c, d)| (c * BLOCK).saturating_add_signed(d));
    prop_oneof![
        3 => edge,
        2 => block,
        2 => 0..5 * CHUNK,
        2 => 0..5000u64,
        1 => (0..80u64).prop_map(|p| p * 4096)
    ]
}

fn length() -> impl Strategy<Value = usize> {
    prop_oneof![
        4 => 1..300usize,
        2 => (1..33usize).prop_map(|p| p * 4096),
        1 => 1..200_000usize,
        1 => (BLOCK as usize - 100)..=(BLOCK as usize + 100),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let i = || any::<prop::sample::Index>().prop_map(|i| i.index(1 << 20));
    let name = || 0..5u8;
    let modes = prop_oneof![
        Just(0),
        Just(libc::FALLOC_FL_KEEP_SIZE),
        Just(libc::FALLOC_FL_KEEP_SIZE | libc::FALLOC_FL_PUNCH_HOLE),
        Just(libc::FALLOC_FL_ZERO_RANGE),
        Just(libc::FALLOC_FL_KEEP_SIZE | libc::FALLOC_FL_ZERO_RANGE),
    ];
    prop_oneof![
        6 => (i(), name()).prop_map(|(d, n)| Op::File(d, n)),
        4 => (i(), name()).prop_map(|(d, n)| Op::Dir(d, n)),
        1 => (i(), name(), prop::collection::vec(1..255u8, 1..200)).prop_map(|(d, n, t)| Op::Symlink(d, n, t)),
        3 => (i(), name()).prop_map(|(d, n)| Op::Unlink(d, n)),
        2 => (i(), name()).prop_map(|(d, n)| Op::Rmdir(d, n)),
        2 => (i(), i(), name()).prop_map(|(f, d, n)| Op::Link(f, d, n)),
        6 => (i(), name(), i(), name(), 0..4u8).prop_map(|(a, b, c, d, e)| Op::Rename(a, b, c, d, e)),
        12 => (i(), offset(), length(), 1..=255u8).prop_map(|(f, o, l, b)| Op::Write(f, o, l, b)),
        5 => (i(), offset()).prop_map(|(f, o)| Op::Truncate(f, o)),
        5 => (i(), modes, offset(), length()).prop_map(|(f, m, o, l)| Op::Fallocate(f, m, o, l as u64)),
        2 => (i(), offset(), i(), offset(), length()).prop_map(|(a, b, c, d, l)| Op::Copy(a, b, c, d, l as u64)),
        5 => (i(), offset(), length()).prop_map(|(f, o, l)| Op::Read(f, o, l)),
        3 => (i(), offset(), any::<bool>()).prop_map(|(f, o, d)| Op::Seek(f, o, d)),
        2 => (i(), name(), prop::option::of(prop::collection::vec(any::<u8>(), 0..100)))
            .prop_map(|(f, n, v)| Op::Xattr(f, n, v)),
        2 => Just(Op::Sync),
        1 => Just(Op::Reopen),
        1 => any::<u64>().prop_map(Op::Crash),
    ]
}

#[derive(Clone, Debug, PartialEq)]
enum Node {
    File(Vec<u8>),
    Dir(BTreeMap<u8, Ino>),
    Symlink(Vec<u8>),
    Whiteout,
}

type Xattrs = BTreeMap<u8, Vec<u8>>;

#[derive(Clone, Debug, PartialEq, Default)]
struct Model(BTreeMap<Ino, (Node, Xattrs)>);

type Answer<T> = Result<T, i32>;

impl Model {
    fn dir(&mut self, ino: Ino) -> &mut BTreeMap<u8, Ino> {
        match self.0.get_mut(&ino) {
            Some((Node::Dir(entries), _)) => entries,
            other => panic!("{ino} is {other:?}"),
        }
    }

    fn file(&mut self, ino: Ino) -> &mut Vec<u8> {
        match self.0.get_mut(&ino) {
            Some((Node::File(data), _)) => data,
            other => panic!("{ino} is {other:?}"),
        }
    }

    fn is_dir(&self, ino: Ino) -> bool {
        matches!(self.0[&ino].0, Node::Dir(_))
    }

    fn pick(&self, seed: usize, want: impl Fn(&Node) -> bool) -> Option<Ino> {
        let all: Vec<Ino> = self
            .0
            .iter()
            .filter(|(_, (n, _))| want(n))
            .map(|(i, _)| *i)
            .collect();
        (!all.is_empty()).then(|| all[seed % all.len()])
    }

    fn parents(&self, ino: Ino) -> usize {
        self.0
            .values()
            .map(|(n, _)| {
                if let Node::Dir(e) = n {
                    e.values().filter(|&&c| c == ino).count()
                } else {
                    0
                }
            })
            .sum()
    }

    fn drop_if_unnamed(&mut self, ino: Ino) {
        if self.parents(ino) == 0 {
            self.0.remove(&ino);
        }
    }

    fn below(&self, ino: Ino, ancestor: Ino) -> bool {
        ino == ancestor
            || match &self.0[&ancestor].0 {
                Node::Dir(e) => e.values().any(|&c| self.is_dir(c) && self.below(ino, c)),
                _ => false,
            }
    }

    /// Checks what the kernel would refuse, then what the store must.
    fn rename(&mut self, from: Ino, a: u8, to: Ino, b: u8, mode: RenameMode) -> Answer<()> {
        let moved = *self.dir(from).get(&a).ok_or(libc::ENOENT)?;
        let target = self.dir(to).get(&b).copied();
        match (mode, target) {
            (RenameMode::NoReplace, Some(_)) => return Err(libc::EEXIST),
            (RenameMode::Exchange, None) => return Err(libc::ENOENT),
            _ => {}
        }
        if target == Some(moved) {
            return Ok(());
        }
        if self.is_dir(moved) && self.below(to, moved) {
            return Err(libc::EINVAL);
        }
        if let (RenameMode::Exchange, Some(target)) = (mode, target) {
            if self.is_dir(target) && self.below(from, target) {
                return Err(libc::EINVAL);
            }
            self.dir(from).insert(a, target);
            self.dir(to).insert(b, moved);
            return Ok(());
        }
        if let Some(target) = target {
            match (self.is_dir(moved), self.is_dir(target)) {
                (true, false) => return Err(libc::ENOTDIR),
                (false, true) => return Err(libc::EISDIR),
                (true, true) if !self.dir(target).is_empty() => return Err(libc::ENOTEMPTY),
                _ => {}
            }
        }
        self.dir(from).remove(&a);
        self.dir(to).insert(b, moved);
        if let Some(target) = target {
            self.drop_if_unnamed(target);
        }
        Ok(())
    }
}

fn answer<T>(r: store::Result<T>) -> Answer<T> {
    r.map_err(|e| match e {
        Error::Errno(n) => n,
        e => panic!("the store failed: {e}"),
    })
}

/// Reads everything back through the public interface.
fn read_back(store: &Store) -> Model {
    let mut model = Model::default();
    let mut todo = vec![ROOT];
    while let Some(ino) = todo.pop() {
        if model.0.contains_key(&ino) {
            continue;
        }
        let inode = store.getattr(ino).unwrap();
        let node = match inode.kind() {
            libc::S_IFDIR => {
                let mut entries = BTreeMap::new();
                let mut position = 0;
                let mut subdirs = 0;
                loop {
                    // Few at a time, to go through the resuming code.
                    let items = store.list(ino, position, 3).unwrap();
                    let Some(last) = items.last() else { break };
                    position = last.position;
                    for item in items.iter().filter(|i| i.name[0] != b'.') {
                        let found = store.lookup(ino, &item.name).unwrap().unwrap();
                        assert_eq!(found, item.inode);
                        assert_eq!(found, store.getattr(found.ino).unwrap());
                        if found.kind() == libc::S_IFDIR {
                            subdirs += 1;
                        }
                        assert!(entries.insert(item.name[0], item.inode.ino).is_none());
                        todo.push(item.inode.ino);
                    }
                }
                // A directory is linked by its `.` and by the `..` of each subdirectory.
                assert_eq!(inode.nlink, 2 + subdirs, "link count of directory {ino}");
                Node::Dir(entries)
            }
            libc::S_IFLNK => Node::Symlink(store.readlink(ino).unwrap()),
            libc::S_IFREG => {
                let mut data = Vec::new();
                store.read_file(ino, 0, 1 << 24, &mut data).unwrap();
                assert_eq!(data.len() as u64, inode.size);
                Node::File(data)
            }
            _ => Node::Whiteout,
        };
        let names = store.listxattr(ino).unwrap();
        let xattrs = names
            .split(|&b| b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| (n[5], store.getxattr(ino, n).unwrap()))
            .collect();
        model.0.insert(ino, (node, xattrs));
    }
    model
}

struct Run {
    dir: tempfile::TempDir,
    generation: u32,
    store: Arc<Store>,
    model: Model,
    /// What a crash may bring back: the last synced state and all since.
    since_sync: Vec<Model>,
    /// Length of the log at that time.
    durable: u64,
}

fn log_of(image: &Path) -> std::path::PathBuf {
    let mut p = image.as_os_str().to_owned();
    p.push("-wal");
    p.into()
}

impl Run {
    fn new() -> Run {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let image = dir.path().join("0");
        store::create(&image, 0o755, 0, 0).unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        let model = Model([(ROOT, (Node::Dir(BTreeMap::new()), Xattrs::new()))].into());
        let mut run = Run {
            dir,
            generation: 0,
            store,
            since_sync: vec![model.clone()],
            model,
            durable: 0,
        };
        run.sync();
        run
    }

    fn image(&self) -> std::path::PathBuf {
        self.dir.path().join(self.generation.to_string())
    }

    fn sync(&mut self) {
        self.store.sync().unwrap();
        self.since_sync = vec![self.model.clone()];
        self.durable = std::fs::metadata(log_of(&self.image())).unwrap().len();
    }

    fn open(&mut self) {
        assert_eq!(check(&self.image()).unwrap(), Vec::<String>::new());
        self.store = Store::open(&self.image(), Options::default()).unwrap();
    }

    fn name(n: u8) -> [u8; 3] {
        [b'a' + n, 0xff, b'\n']
    }

    fn create(&mut self, dir: usize, name: u8, mode: u32, node: Node) {
        let dir = self.model.pick(dir, |n| matches!(n, Node::Dir(_))).unwrap();
        let target = if let Node::Symlink(t) = &node {
            t.clone()
        } else {
            vec![]
        };
        let new = New {
            mode,
            target: &target,
            ..New::default()
        };
        let got = answer(self.store.create(dir, &Run::name(name), &new));
        if self.model.dir(dir).contains_key(&(b'a' + name)) {
            assert_eq!(got.unwrap_err(), libc::EEXIST);
        } else {
            let ino = got.unwrap().ino;
            self.model.dir(dir).insert(b'a' + name, ino);
            self.model.0.insert(ino, (node, Xattrs::new()));
        }
    }

    fn file(&self, seed: usize) -> Option<Ino> {
        self.model.pick(seed, |n| matches!(n, Node::File(_)))
    }

    fn directory(&self, seed: usize) -> Ino {
        self.model
            .pick(seed, |n| matches!(n, Node::Dir(_)))
            .unwrap()
    }

    fn apply(&mut self, op: &Op) {
        match *op {
            Op::File(d, n) => self.create(d, n, libc::S_IFREG | 0o644, Node::File(vec![])),
            Op::Dir(d, n) => self.create(d, n, libc::S_IFDIR | 0o755, Node::Dir(BTreeMap::new())),
            Op::Symlink(d, n, ref t) => {
                self.create(d, n, libc::S_IFLNK | 0o777, Node::Symlink(t.clone()))
            }
            Op::Unlink(d, n) | Op::Rmdir(d, n) => {
                let dir = self.directory(d);
                let is_rmdir = matches!(op, Op::Rmdir(..));
                let name = Run::name(n);
                let got = answer(if is_rmdir {
                    self.store.rmdir(dir, &name)
                } else {
                    self.store.unlink(dir, &name)
                });
                let child = self.model.dir(dir).get(&(b'a' + n)).copied();
                let expected = match child {
                    None => Err(libc::ENOENT),
                    Some(c) if is_rmdir && !self.model.is_dir(c) => Err(libc::ENOTDIR),
                    Some(c) if !is_rmdir && self.model.is_dir(c) => Err(libc::EISDIR),
                    Some(c) if is_rmdir && !self.model.dir(c).is_empty() => Err(libc::ENOTEMPTY),
                    Some(c) => {
                        self.model.dir(dir).remove(&(b'a' + n));
                        self.model.drop_if_unnamed(c);
                        Ok(())
                    }
                };
                assert_eq!(got, expected);
            }
            Op::Link(f, d, n) => {
                let (Some(file), dir) = (self.file(f), self.directory(d)) else {
                    return;
                };
                let got = answer(self.store.link(file, dir, &Run::name(n))).map(|_| ());
                if self.model.dir(dir).contains_key(&(b'a' + n)) {
                    assert_eq!(got, Err(libc::EEXIST));
                } else {
                    assert_eq!(got, Ok(()));
                    self.model.dir(dir).insert(b'a' + n, file);
                }
            }
            Op::Rename(d1, a, d2, b, mode) => {
                let (from, to) = (self.directory(d1), self.directory(d2));
                let mode = [
                    RenameMode::Replace,
                    RenameMode::NoReplace,
                    RenameMode::Exchange,
                    RenameMode::Whiteout,
                ][mode as usize];
                let before = self.model.dir(from).get(&(b'a' + a)).copied();
                let got =
                    answer(
                        self.store
                            .rename(from, &Run::name(a), to, &Run::name(b), mode, (0, 0)),
                    );
                assert_eq!(got, self.model.rename(from, b'a' + a, to, b'a' + b, mode));
                let gone = !self.model.dir(from).contains_key(&(b'a' + a));
                if mode == RenameMode::Whiteout && got.is_ok() && before.is_some() && gone {
                    let whiteout = self.store.lookup(from, &Run::name(a)).unwrap().unwrap();
                    self.model.dir(from).insert(b'a' + a, whiteout.ino);
                    self.model
                        .0
                        .insert(whiteout.ino, (Node::Whiteout, Xattrs::new()));
                }
            }
            Op::Write(f, offset, len, byte) => {
                let Some(file) = self.file(f) else { return };
                let data: Vec<u8> = (0..len).map(|i| byte.wrapping_add(i as u8)).collect();
                self.store.write_file(file, offset, &data, true).unwrap();
                let model = self.model.file(file);
                let end = offset as usize + len;
                model.resize(model.len().max(end), 0);
                model[offset as usize..end].copy_from_slice(&data);
            }
            Op::Truncate(f, size) => {
                let Some(file) = self.file(f) else { return };
                self.store
                    .setattr(
                        file,
                        &Changes {
                            size: Some(size),
                            ..Changes::default()
                        },
                    )
                    .unwrap();
                self.model.file(file).resize(size as usize, 0);
            }
            Op::Fallocate(f, mode, offset, len) => {
                let Some(file) = self.file(f) else { return };
                self.store.fallocate(file, mode, offset, len).unwrap();
                let model = self.model.file(file);
                let end = (offset + len) as usize;
                if mode & (libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_ZERO_RANGE) != 0 {
                    let end = end.min(model.len());
                    if (offset as usize) < end {
                        model[offset as usize..end].fill(0);
                    }
                }
                if mode & libc::FALLOC_FL_KEEP_SIZE == 0 {
                    model.resize(model.len().max(end), 0);
                }
            }
            Op::Copy(a, from, b, to, len) => {
                let (Some(a), Some(b)) = (self.file(a), self.file(b)) else {
                    return;
                };
                // The kernel refuses ranges that overlap.
                if a == b && from < to + len && to < from + len {
                    return;
                }
                let source = self.model.file(a).clone();
                let end = source.len().min((from + len) as usize);
                let data = source.get(from as usize..end).unwrap_or(&[]);
                assert_eq!(
                    self.store.copy(a, from, b, to, len).unwrap(),
                    data.len() as u64
                );
                if !data.is_empty() {
                    let model = self.model.file(b);
                    let end = to as usize + data.len();
                    model.resize(model.len().max(end), 0);
                    model[to as usize..end].copy_from_slice(data);
                }
            }
            Op::Read(f, offset, len) => {
                let Some(file) = self.file(f) else { return };
                let mut got = Vec::new();
                self.store.read_file(file, offset, len, &mut got).unwrap();
                let model = self.model.file(file);
                let end = model.len().min(offset as usize + len);
                assert!(got == model.get(offset as usize..end).unwrap_or(&[]));
            }
            Op::Seek(f, offset, data) => {
                let Some(file) = self.file(f) else { return };
                let got = answer(self.store.seek(
                    file,
                    offset,
                    if data { Seek::Data } else { Seek::Hole },
                ));
                let model = self.model.file(file);
                let at = offset as usize;
                if at >= model.len() {
                    return assert_eq!(got, Err(libc::ENXIO));
                }
                // Data may be reported where there are only zeros, not the opposite.
                match got {
                    Ok(p) => {
                        let p = p as usize;
                        assert!(at <= p && p <= model.len());
                        assert!(!data || model[at..p].iter().all(|&b| b == 0));
                    }
                    Err(e) => {
                        assert!(data && e == libc::ENXIO);
                        assert!(model[at..].iter().all(|&b| b == 0));
                    }
                }
            }
            Op::Xattr(f, n, ref value) => {
                let Some(ino) = self.model.pick(f, |_| true) else {
                    return;
                };
                let name = [b"user.".as_slice(), &[b'a' + n]].concat();
                let xattrs = &mut self.model.0.get_mut(&ino).unwrap().1;
                match value {
                    Some(v) => {
                        self.store
                            .setxattr(ino, &name, v, store::SetMode::Any, false)
                            .unwrap();
                        xattrs.insert(b'a' + n, v.clone());
                    }
                    None => {
                        let got = answer(self.store.removexattr(ino, &name));
                        assert_eq!(
                            got,
                            xattrs.remove(&(b'a' + n)).map(|_| ()).ok_or(libc::ENODATA)
                        );
                    }
                }
            }
            Op::Sync => self.sync(),
            Op::Reopen => {
                self.store.close().unwrap();
                self.open();
                assert_eq!(read_back(&self.store), self.model);
                self.sync();
            }
            Op::Crash(seed) => {
                // The files as the kernel has them, except for the end of the
                // log: a power cut may lose any part that was not flushed.
                let old = self.image();
                self.generation += 1;
                let new = self.image();
                std::fs::copy(&old, &new).unwrap();
                let log = std::fs::read(log_of(&old)).unwrap();
                let lost = log.len() as u64 - self.durable;
                let kept = self.durable + if lost == 0 { 0 } else { seed % (lost + 1) };
                std::fs::write(log_of(&new), &log[..kept as usize]).unwrap();
                self.store.close().unwrap();
                self.open();
                let found = read_back(&self.store);
                assert!(
                    self.since_sync.contains(&found),
                    "a crash led to a state that never was"
                );
                self.model = found;
                self.sync();
            }
        }
        self.since_sync.push(self.model.clone());
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").map_or(64, |n| n.parse().unwrap()),
        max_shrink_iters: 2000,
        failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn behaves_like_the_model(ops in prop::collection::vec(op(), 1..120)) {
        let mut run = Run::new();
        for op in &ops {
            run.apply(op);
        }
        prop_assert_eq!(read_back(&run.store), run.model.clone());
        run.store.close().unwrap();
        prop_assert_eq!(check(&run.image()).unwrap(), Vec::<String>::new());
        run.open();
        prop_assert_eq!(read_back(&run.store), run.model.clone());
        run.store.close().unwrap();
    }
}
