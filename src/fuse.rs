//! Translates the FUSE protocol to the store.
//!
//! The kernel is the only user of the image, so it may cache everything for as
//! long as it wants: names, their absence, attributes and data, including data
//! not written yet. It also checks permissions, and handles locks by itself.
//!
//! Files are not "opened" here. The kernel tells which inodes it uses with
//! lookups and forgets, and needs no more once `open` answered `ENOSYS`.

use std::cell::RefCell;
use std::ffi::CStr;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::{
    CreateIn, FsOptions, OpenOptions, SETXATTR_ACL_KILL_SGID, SetattrValid, WRITE_KILL_PRIV,
    stat64, statvfs64,
};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, GetxattrReply, ListxattrReply, ZeroCopyReader,
    ZeroCopyWriter,
};
use tracing::info;

use crate::store::{Changes, Ino, Inode, New, RenameMode, Seek, SetMode, Store, now};

const FOREVER: Duration = Duration::from_secs(365 * 24 * 3600);
/// Largest copy done in one request, so that it can be interrupted.
const MAX_COPY: u64 = 64 << 20;
/// `lseek` arguments, absent from libc on some targets.
const SEEK_DATA: u32 = 3;
const SEEK_HOLE: u32 = 4;

thread_local! {
    /// Where data passes between the protocol and the store. The kernel sends at
    /// most 1 MiB at a time, so this is also the most that a thread keeps.
    static BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// The FUSE protocol on top of a store, for the host and for virtual machines.
pub struct Fuse(pub Arc<Store>);

fn error<T>(errno: i32) -> io::Result<T> {
    Err(io::Error::from_raw_os_error(errno))
}

fn split_time(t: i64) -> (i64, i64) {
    (t.div_euclid(1_000_000_000), t.rem_euclid(1_000_000_000))
}

fn join_time(sec: i64, nsec: i64) -> i64 {
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

fn stat(i: &Inode) -> stat64 {
    let mut st: stat64 = unsafe { std::mem::zeroed() };
    st.st_ino = i.ino;
    st.st_mode = i.mode;
    st.st_nlink = i.nlink.into();
    st.st_uid = i.uid;
    st.st_gid = i.gid;
    st.st_rdev = i.rdev.into();
    st.st_size = i.size as i64;
    st.st_blksize = 4096;
    st.st_blocks = i.alloc.div_ceil(512) as i64;
    (st.st_atime, st.st_atime_nsec) = split_time(i.atime);
    (st.st_mtime, st.st_mtime_nsec) = split_time(i.mtime);
    (st.st_ctime, st.st_ctime_nsec) = split_time(i.ctime);
    st
}

/// What the kernel learns about a file. It may remember it for ever: nobody else
/// changes the image.
///
/// A number is given again once its file is erased. The generation tells the two
/// files apart: it is the birth time, which is fixed for a file and differs from
/// one file to the next up to the resolution of the clock.
fn entry(i: &Inode) -> Entry {
    Entry {
        inode: i.ino,
        generation: i.btime as u64,
        attr: stat(i),
        attr_flags: 0,
        attr_timeout: FOREVER,
        entry_timeout: FOREVER,
    }
}

impl Fuse {
    /// The answer for an inode the kernel will use until it forgets it.
    fn give(&self, inode: &Inode) -> Entry {
        self.0.hold(inode.ino);
        entry(inode)
    }

    fn create(&self, parent: Ino, name: &CStr, new: &New<'_>) -> io::Result<Entry> {
        Ok(self.give(&self.0.create(parent, name.to_bytes(), new)?))
    }
}

fn new_file(ctx: &Context, mode: u32, umask: u32) -> New<'static> {
    New {
        mode,
        umask,
        uid: ctx.uid,
        gid: ctx.gid,
        rdev: 0,
        target: &[],
    }
}

/// The type of a file, as directories show it.
fn dirent_type(inode: &Inode) -> u32 {
    inode.kind() >> 12
}

impl FileSystem for Fuse {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        // A new kernel, or the same after a reboot, knows nothing yet.
        self.0.release_all();
        let mut want = FsOptions::ASYNC_READ
            | FsOptions::BIG_WRITES
            | FsOptions::MAX_PAGES
            | FsOptions::ASYNC_DIO
            | FsOptions::PARALLEL_DIROPS
            | FsOptions::DO_READDIRPLUS
            | FsOptions::READDIRPLUS_AUTO
            | FsOptions::WRITEBACK_CACHE
            | FsOptions::CACHE_SYMLINKS
            | FsOptions::ZERO_MESSAGE_OPEN
            | FsOptions::ZERO_MESSAGE_OPENDIR
            | FsOptions::ABORT_ERROR
            | FsOptions::SETXATTR_EXT
            | FsOptions::HAS_SYNCFS;
        // Permissions beyond the mode. The umask then depends on the directory,
        // so it is applied here.
        want |= FsOptions::POSIX_ACL | FsOptions::DONT_MASK;
        // Without this, the kernel asks for `security.capability` before every
        // single write.
        want |= FsOptions::HANDLE_KILLPRIV_V2;
        info!("connected to the kernel");
        Ok(want & capable)
    }

    fn destroy(&self) {
        self.0.release_all();
        let _ = self.0.sync();
        info!("disconnected from the kernel");
    }

    fn lookup(&self, _: &Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        match self.0.lookup(parent, name.to_bytes())? {
            Some(inode) => Ok(self.give(&inode)),
            // Inode 0 lets the kernel remember that there is nothing.
            None => Ok(Entry {
                entry_timeout: FOREVER,
                ..Entry::default()
            }),
        }
    }

    fn forget(&self, _: &Context, inode: u64, count: u64) {
        self.0.release([(inode, count)]);
    }

    fn batch_forget(&self, _: &Context, requests: Vec<(u64, u64)>) {
        self.0.release(requests);
    }

    fn getattr(&self, _: &Context, inode: u64, _: Option<u64>) -> io::Result<(stat64, Duration)> {
        Ok((stat(&self.0.getattr(inode)?), FOREVER))
    }

    fn setattr(
        &self,
        _: &Context,
        inode: u64,
        attr: stat64,
        _: Option<u64>,
        valid: SetattrValid,
    ) -> io::Result<(stat64, Duration)> {
        let given = |flag, value: u32| valid.contains(flag).then_some(value);
        let time = |set, set_now, sec, nsec| {
            if valid.contains(set_now) {
                Some(now())
            } else {
                valid.contains(set).then(|| join_time(sec, nsec))
            }
        };
        let changes = Changes {
            mode: given(SetattrValid::MODE, attr.st_mode),
            uid: given(SetattrValid::UID, attr.st_uid),
            gid: given(SetattrValid::GID, attr.st_gid),
            size: valid
                .contains(SetattrValid::SIZE)
                .then_some(attr.st_size as u64),
            atime: time(
                SetattrValid::ATIME,
                SetattrValid::ATIME_NOW,
                attr.st_atime,
                attr.st_atime_nsec,
            ),
            mtime: time(
                SetattrValid::MTIME,
                SetattrValid::MTIME_NOW,
                attr.st_mtime,
                attr.st_mtime_nsec,
            ),
            ctime: valid
                .contains(SetattrValid::CTIME)
                .then(|| join_time(attr.st_ctime, attr.st_ctime_nsec)),
            drop_suid: valid.contains(SetattrValid::KILL_SUIDGID),
        };
        Ok((stat(&self.0.setattr(inode, &changes)?), FOREVER))
    }

    fn readlink(&self, _: &Context, inode: u64) -> io::Result<Vec<u8>> {
        Ok(self.0.readlink(inode)?)
    }

    fn symlink(
        &self,
        ctx: &Context,
        linkname: &CStr,
        parent: u64,
        name: &CStr,
    ) -> io::Result<Entry> {
        let new = New {
            target: linkname.to_bytes(),
            ..new_file(ctx, libc::S_IFLNK | 0o777, 0)
        };
        self.create(parent, name, &new)
    }

    fn mknod(
        &self,
        ctx: &Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        rdev: u32,
        umask: u32,
    ) -> io::Result<Entry> {
        self.create(
            parent,
            name,
            &New {
                rdev,
                ..new_file(ctx, mode, umask)
            },
        )
    }

    fn mkdir(
        &self,
        ctx: &Context,
        parent: u64,
        name: &CStr,
        mode: u32,
        umask: u32,
    ) -> io::Result<Entry> {
        let mode = libc::S_IFDIR | (mode & 0o7777);
        self.create(parent, name, &new_file(ctx, mode, umask))
    }

    fn create(
        &self,
        ctx: &Context,
        parent: u64,
        name: &CStr,
        args: CreateIn,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions, Option<u32>)> {
        let mode = libc::S_IFREG | (args.mode & 0o7777);
        let entry = self.create(parent, name, &new_file(ctx, mode, args.umask))?;
        Ok((entry, None, OpenOptions::KEEP_CACHE, None))
    }

    fn tmpfile(
        &self,
        ctx: &Context,
        parent: u64,
        args: CreateIn,
    ) -> io::Result<(Entry, Option<u64>, OpenOptions, Option<u32>)> {
        let mode = libc::S_IFREG | (args.mode & 0o7777);
        let inode = self
            .0
            .create_unnamed(parent, &new_file(ctx, mode, args.umask))?;
        Ok((entry(&inode), None, OpenOptions::KEEP_CACHE, None))
    }

    fn unlink(&self, _: &Context, parent: u64, name: &CStr) -> io::Result<()> {
        Ok(self.0.unlink(parent, name.to_bytes())?)
    }

    fn rmdir(&self, _: &Context, parent: u64, name: &CStr) -> io::Result<()> {
        Ok(self.0.rmdir(parent, name.to_bytes())?)
    }

    fn rename(
        &self,
        ctx: &Context,
        olddir: u64,
        oldname: &CStr,
        newdir: u64,
        newname: &CStr,
        flags: u32,
    ) -> io::Result<()> {
        let mode = match flags {
            0 => RenameMode::Replace,
            libc::RENAME_NOREPLACE => RenameMode::NoReplace,
            libc::RENAME_EXCHANGE => RenameMode::Exchange,
            libc::RENAME_WHITEOUT => RenameMode::Whiteout,
            _ => return error(libc::EINVAL),
        };
        let who = (ctx.uid, ctx.gid);
        Ok(self.0.rename(
            olddir,
            oldname.to_bytes(),
            newdir,
            newname.to_bytes(),
            mode,
            who,
        )?)
    }

    fn link(&self, _: &Context, inode: u64, newparent: u64, newname: &CStr) -> io::Result<Entry> {
        Ok(self.give(&self.0.link(inode, newparent, newname.to_bytes())?))
    }

    fn open(
        &self,
        _: &Context,
        _: u64,
        _: u32,
        _: u32,
    ) -> io::Result<(Option<u64>, OpenOptions, Option<u32>)> {
        error(libc::ENOSYS)
    }

    fn opendir(&self, _: &Context, _: u64, _: u32) -> io::Result<(Option<u64>, OpenOptions)> {
        error(libc::ENOSYS)
    }

    fn read(
        &self,
        _: &Context,
        inode: u64,
        _: u64,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _: Option<u64>,
        _: u32,
    ) -> io::Result<usize> {
        BUFFER.with_borrow_mut(|buf| {
            self.0.read_file(inode, offset, size as usize, buf)?;
            w.write_all(buf)?;
            Ok(buf.len())
        })
    }

    fn write(
        &self,
        _: &Context,
        inode: u64,
        _: u64,
        r: &mut dyn ZeroCopyReader,
        size: u32,
        offset: u64,
        _: Option<u64>,
        _: bool,
        _: u32,
        fuse_flags: u32,
    ) -> io::Result<usize> {
        BUFFER.with_borrow_mut(|buf| {
            buf.resize(size as usize, 0);
            r.read_exact(buf)?;
            self.0
                .write_file(inode, offset, buf, fuse_flags & WRITE_KILL_PRIV != 0)?;
            Ok(buf.len())
        })
    }

    fn fsync(&self, _: &Context, inode: u64, _: bool, _: u64) -> io::Result<()> {
        Ok(self.0.sync_inode(inode)?)
    }

    fn fsyncdir(&self, _: &Context, inode: u64, _: bool, _: u64) -> io::Result<()> {
        Ok(self.0.sync_inode(inode)?)
    }

    fn syncfs(&self, _: &Context, _: u64) -> io::Result<()> {
        Ok(self.0.sync()?)
    }

    fn fallocate(
        &self,
        _: &Context,
        inode: u64,
        _: u64,
        mode: u32,
        offset: u64,
        length: u64,
    ) -> io::Result<()> {
        Ok(self.0.fallocate(inode, mode as i32, offset, length)?)
    }

    fn lseek(&self, _: &Context, inode: u64, _: u64, offset: u64, whence: u32) -> io::Result<u64> {
        let what = match whence {
            SEEK_DATA => Seek::Data,
            SEEK_HOLE => Seek::Hole,
            _ => return error(libc::EINVAL),
        };
        Ok(self.0.seek(inode, offset, what)?)
    }

    fn copy_file_range(
        &self,
        _: &Context,
        inode_in: u64,
        _: u64,
        offset_in: u64,
        inode_out: u64,
        _: u64,
        offset_out: u64,
        len: u64,
        flags: u64,
    ) -> io::Result<u32> {
        if flags != 0 {
            return error(libc::EINVAL);
        }
        Ok(self.0.copy(
            inode_in,
            offset_in,
            inode_out,
            offset_out,
            len.min(MAX_COPY),
        )? as u32)
    }

    fn statfs(&self, _: &Context, _: u64) -> io::Result<statvfs64> {
        const BLOCK: u64 = 4096;
        let (used, free) = self.0.space()?;
        let mut st: statvfs64 = unsafe { std::mem::zeroed() };
        st.f_bsize = BLOCK;
        st.f_frsize = BLOCK;
        st.f_blocks = (used + free) / BLOCK;
        st.f_bfree = free / BLOCK;
        st.f_bavail = st.f_bfree;
        // A file's number is a 64-bit row ID, so the files that can still be made are the
        // numbers above the highest one in use (`Store::inodes`). Not 32-bit: that once
        // showed 4 billion files. Space still limits them, which `f_bfree` shows.
        let (used, free) = self.0.inodes()?;
        st.f_files = used + free;
        st.f_ffree = free;
        st.f_favail = free;
        st.f_namemax = 255;
        Ok(st)
    }

    fn setxattr(
        &self,
        ctx: &Context,
        inode: u64,
        name: &CStr,
        value: &[u8],
        flags: u32,
    ) -> io::Result<()> {
        let how = match flags as i32 {
            0 => SetMode::Any,
            libc::XATTR_CREATE => SetMode::Create,
            libc::XATTR_REPLACE => SetMode::Replace,
            _ => return error(libc::EINVAL),
        };
        let drop_sgid = ctx.setxattr_flags & SETXATTR_ACL_KILL_SGID != 0;
        Ok(self
            .0
            .setxattr(inode, name.to_bytes(), value, how, drop_sgid)?)
    }

    fn getxattr(
        &self,
        _: &Context,
        inode: u64,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        let value = self.0.getxattr(inode, name.to_bytes())?;
        match size as usize {
            0 => Ok(GetxattrReply::Count(value.len() as u32)),
            max if value.len() > max => error(libc::ERANGE),
            _ => Ok(GetxattrReply::Value(value)),
        }
    }

    fn listxattr(&self, _: &Context, inode: u64, size: u32) -> io::Result<ListxattrReply> {
        let names = self.0.listxattr(inode)?;
        match size as usize {
            0 => Ok(ListxattrReply::Count(names.len() as u32)),
            max if names.len() > max => error(libc::ERANGE),
            _ => Ok(ListxattrReply::Names(names)),
        }
    }

    fn removexattr(&self, _: &Context, inode: u64, name: &CStr) -> io::Result<()> {
        Ok(self.0.removexattr(inode, name.to_bytes())?)
    }

    fn readdir(
        &self,
        _: &Context,
        inode: u64,
        _: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        // The smallest entry takes 32 bytes.
        for item in self.0.list(inode, offset, size as usize / 32 + 1)? {
            let line = DirEntry {
                ino: item.inode.ino,
                offset: item.position,
                type_: dirent_type(&item.inode),
                name: &item.name,
            };
            if add_entry(line)? == 0 {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus(
        &self,
        _: &Context,
        inode: u64,
        _: u64,
        size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> io::Result<usize>,
    ) -> io::Result<()> {
        // The smallest entry takes 160 bytes.
        for item in self.0.list(inode, offset, size as usize / 160 + 1)? {
            let line = DirEntry {
                ino: item.inode.ino,
                offset: item.position,
                type_: dirent_type(&item.inode),
                name: &item.name,
            };
            // The kernel does not count `.` and `..` as lookups.
            if item.name == b"." || item.name == b".." {
                if add_entry(line, Entry::default())? == 0 {
                    break;
                }
                continue;
            }
            let entry = self.give(&item.inode);
            // An entry that does not fit is not sent, so not to be forgotten.
            match add_entry(line, entry) {
                Ok(n) if n > 0 => {}
                refused => {
                    self.0.release([(item.inode.ino, 1)]);
                    refused?;
                    break;
                }
            }
        }
        Ok(())
    }
}
