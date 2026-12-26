//! Which inodes are in use by the kernel. A deleted file keeps its data until
//! the last user is gone.

use std::collections::HashSet;
use std::collections::hash_map::{Entry, HashMap};

use rusqlite::params;

use super::error::Result;
use super::{CHUNK_BITS, Ino, Inode, Store, lock};

/// Chunks erased at once: other operations wait in the meantime.
const ERASE_CHUNKS: i64 = 128;

/// Which inodes the kernel still uses. A file without a name lives until then.
pub struct Usage {
    /// How many times the kernel was given each inode, minus how many times it
    /// gave them back.
    refs: HashMap<Ino, u64>,
    /// Inodes without a name.
    orphans: HashSet<Ino>,
}

impl Usage {
    pub fn new(orphans: &[Ino]) -> Usage {
        Usage {
            refs: HashMap::new(),
            orphans: orphans.iter().copied().collect(),
        }
    }
}

impl Store {
    /// The kernel learns about an inode.
    pub fn hold(&self, ino: Ino) {
        *lock(&self.usage).refs.entry(ino).or_default() += 1;
    }

    /// The kernel forgets about an inode it was given `count` times.
    pub fn release(&self, inodes: impl IntoIterator<Item = (Ino, u64)>) {
        let mut reap = Vec::new();
        {
            let mut usage = lock(&self.usage);
            for (ino, count) in inodes {
                if let Entry::Occupied(mut e) = usage.refs.entry(ino) {
                    *e.get_mut() = e.get().saturating_sub(count);
                    if *e.get() == 0 {
                        e.remove();
                        if usage.orphans.contains(&ino) {
                            reap.push(ino);
                        }
                    }
                }
            }
        }
        self.reap(reap);
    }

    /// The kernel restarted, and with it goes everything it used.
    pub fn release_all(&self) {
        let reap = {
            let mut usage = lock(&self.usage);
            usage.refs = HashMap::new();
            usage.orphans.iter().copied().collect()
        };
        self.reap(reap);
    }

    /// An inode lost its last name.
    pub(super) fn orphaned(&self, ino: Ino) {
        let unused = {
            let mut usage = lock(&self.usage);
            usage.orphans.insert(ino);
            !usage.refs.contains_key(&ino)
        };
        if unused {
            self.reap(vec![ino]);
        }
    }

    /// An inode created without a name got one.
    pub(super) fn adopted(&self, ino: Ino) {
        lock(&self.usage).orphans.remove(&ino);
    }

    /// Leaves inodes to the janitor, which erases them.
    fn reap(&self, mut inodes: Vec<Ino>) {
        if !inodes.is_empty() {
            lock(&self.signals).reap.append(&mut inodes);
            self.wake.notify_all();
        }
    }

    /// Erases part of a file without a name. Returns true when nothing is left.
    pub(super) fn erase_some(&self, ino: Ino) -> Result<bool> {
        let done = self.mutate(0, |tx| {
            // It may have been queued twice, or have a name again.
            let mut query = tx.conn.prepare_cached("select nlink from inode where id = ?")?;
            let mut rows = query.query([ino as i64])?;
            match rows.next()? {
                Some(r) if r.get::<_, u32>(0)? == 0 => {}
                _ => return Ok(true),
            }
            let first = (ino << CHUNK_BITS) as i64;
            let last = first | ((1 << CHUNK_BITS) - 1);
            let erased = tx
                .conn
                .prepare_cached(
                    "delete from chunk where id in (select id from chunk where id between ? and ? limit ?)",
                )?
                .execute(params![first, last, ERASE_CHUNKS])?;
            if erased as i64 == ERASE_CHUNKS {
                return Ok(false);
            }
            tx.conn.prepare_cached("delete from xattr where inode = ?")?.execute([ino as i64])?;
            tx.conn.prepare_cached("delete from inode where id = ?")?.execute([ino as i64])?;
            tx.touch(ino);
            Ok(true)
        })?;
        if done {
            lock(&self.usage).orphans.remove(&ino);
        }
        Ok(done)
    }

    /// Whether the store still holds an inode, for tests.
    pub fn exists(&self, ino: Ino) -> Result<bool> {
        self.view(ino, |conn| match Inode::load(conn, ino) {
            Ok(_) => Ok(true),
            Err(super::Error::Errno(_)) => Ok(false),
            Err(e) => Err(e),
        })
    }
}
