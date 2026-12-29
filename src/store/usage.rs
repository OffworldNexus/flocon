//! Which inodes are in use by the kernel. A deleted file keeps its data until
//! the last user is gone.

use std::collections::HashSet;
use std::collections::hash_map::{Entry, HashMap};

use super::error::Result;
use super::inode::{has_entries, linked};
use super::{Ino, Inode, Store, data, lock};

/// Blocks erased at once: other operations wait in the meantime.
const ERASE_CHUNKS: i64 = 128;

/// Which inodes the kernel still uses. A file without a name lives until then.
pub struct Usage {
    /// How many times the kernel was given each inode, minus how many times it
    /// gave them back.
    refs: HashMap<Ino, u64>,
    /// Inodes without a name.
    orphans: HashSet<Ino>,
    /// Inodes waiting for the janitor, from the moment they are queued until they
    /// are erased. Each is queued once: an erased number may be given to a new
    /// file at once, and a second entry would erase that file.
    queued: HashSet<Ino>,
}

impl Usage {
    /// `orphans` are queued already: the store queues them when it opens.
    pub fn new(orphans: &[Ino]) -> Usage {
        Usage {
            refs: HashMap::new(),
            orphans: orphans.iter().copied().collect(),
            queued: orphans.iter().copied().collect(),
        }
    }

    /// Marks `inodes` as queued, and returns those that were not yet: they are for
    /// `Store::reap`. The lock under which the caller found them unused must still be
    /// held. Once it is dropped, the janitor may erase an inode, and queuing it then
    /// would erase the next file given its number.
    fn queue(&mut self, inodes: impl IntoIterator<Item = Ino>) -> Vec<Ino> {
        inodes
            .into_iter()
            .filter(|&ino| self.queued.insert(ino))
            .collect()
    }
}

impl Store {
    /// The kernel learns about an inode.
    pub fn hold(&self, ino: Ino) {
        *lock(&self.usage).refs.entry(ino).or_default() += 1;
    }

    /// The kernel forgets about an inode it was given `count` times.
    pub fn release(&self, inodes: impl IntoIterator<Item = (Ino, u64)>) {
        let fresh = {
            let mut usage = lock(&self.usage);
            let mut unused = Vec::new();
            for (ino, count) in inodes {
                if let Entry::Occupied(mut e) = usage.refs.entry(ino) {
                    *e.get_mut() = e.get().saturating_sub(count);
                    if *e.get() == 0 {
                        e.remove();
                        if usage.orphans.contains(&ino) {
                            unused.push(ino);
                        }
                    }
                }
            }
            usage.queue(unused)
        };
        self.reap(fresh);
    }

    /// The kernel restarted, and with it goes everything it used.
    pub fn release_all(&self) {
        let fresh = {
            let mut usage = lock(&self.usage);
            usage.refs = HashMap::new();
            let unused: Vec<Ino> = usage.orphans.iter().copied().collect();
            usage.queue(unused)
        };
        self.reap(fresh);
    }

    /// An inode lost its last name.
    pub(super) fn orphaned(&self, ino: Ino) {
        let fresh = {
            let mut usage = lock(&self.usage);
            usage.orphans.insert(ino);
            let unused = !usage.refs.contains_key(&ino);
            usage.queue(unused.then_some(ino))
        };
        self.reap(fresh);
    }

    /// An inode created without a name got one.
    pub(super) fn adopted(&self, ino: Ino) {
        lock(&self.usage).orphans.remove(&ino);
    }

    /// Leaves to the janitor, which erases them, inodes that `Usage::queue` returned.
    fn reap(&self, fresh: Vec<Ino>) {
        if !fresh.is_empty() {
            lock(&self.signals).reap.extend(fresh);
            self.wake.notify_all();
        }
    }

    /// Erases part of a file without a name. Returns true when nothing is left.
    pub(super) fn erase_some(&self, ino: Ino) -> Result<bool> {
        self.mutate(0, |tx| {
            // It may have a name again, or hold names if it is a directory: then it
            // is not erased, and not queued either. Erasing a directory would take
            // its names, and those of the files in it, with it.
            let orphan = tx
                .conn
                .prepare_cached("select 1 from inode where id = ?")?
                .exists([ino as i64])?
                && !linked(tx.conn, ino)?
                && !has_entries(tx.conn, ino)?;
            if !orphan {
                let mut usage = lock(&self.usage);
                usage.queued.remove(&ino);
                usage.orphans.remove(&ino);
                return Ok(true);
            }
            let erased = data::erase(tx.conn, ino, ERASE_CHUNKS)?;
            if erased as i64 == ERASE_CHUNKS {
                return Ok(false);
            }
            // The cascading deletes of the model take the attributes with the row.
            let removed = tx
                .conn
                .prepare_cached("delete from inode where id = ?")?
                .execute([ino as i64])?;
            tx.store
                .files
                .fetch_sub(removed as i64, std::sync::atomic::Ordering::Relaxed);
            tx.touch(ino);
            // Still under the writer lock: the number is free from now on, and no
            // entry may refer to it any more.
            {
                let mut usage = lock(&self.usage);
                usage.queued.remove(&ino);
                usage.orphans.remove(&ino);
            }
            Ok(true)
        })
    }

    /// Whether the store still holds an inode, for tests.
    pub fn exists(&self, ino: Ino) -> Result<bool> {
        self.view(ino, |conn| match Inode::load_row(conn, ino) {
            Ok(_) => Ok(true),
            Err(super::Error::Errno(_)) => Ok(false),
            Err(e) => Err(e),
        })
    }
}
