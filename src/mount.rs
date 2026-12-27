//! Mounts an image on this machine.

use std::io;
use std::path::Path;
use std::sync::Arc;

use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::{
    Error as TransportError, FuseServing, FuseSession, SyncFuseServing, SyncServingConfig,
};
use nix::mount::MsFlags;

use crate::fuse::Fuse;
use crate::store::Store;

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Whether `program` is found in `PATH`.
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// Says what a failed mount is missing, when it is `fusermount3`. The library
/// reports its failure to start `fusermount3` only as "descriptor I/O error", so
/// the program is named here. A missing `/dev/fuse` or mount point is a session
/// failure of its own, and keeps its message.
fn mount_error(e: TransportError) -> io::Error {
    match e {
        TransportError::IoError(err)
            if err.kind() == io::ErrorKind::NotFound && !on_path("fusermount3") =>
        {
            io::Error::new(
                io::ErrorKind::NotFound,
                "cannot mount without the program fusermount3, which is not installed or not in PATH: \
                 install the package fuse3 of your distribution",
            )
        }
        e => other(e),
    }
}

/// A mount on the host, and the threads that serve it.
pub struct Mount(SyncFuseServing<Fuse>);

impl Mount {
    /// Mounts the filesystem and starts to serve it.
    pub fn new(
        store: Arc<Store>,
        image: &Path,
        mount_point: &Path,
        workers: usize,
    ) -> io::Result<Mount> {
        // Tools split the name of the device at commas.
        let name = image.to_string_lossy().replace(',', "_");
        let mut session = FuseSession::new(mount_point, &name, "flocon", false).map_err(other)?;
        let root = unsafe { libc::geteuid() } == 0;
        let mut flags = MsFlags::MS_NOATIME;
        if !root {
            // What `fusermount3` imposes on ordinary users anyway.
            flags |= MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
        }
        session.set_mount_flags(flags);
        // Others have access according to the permissions of the files, as with
        // any filesystem. Ordinary users need `user_allow_other` in
        // `/etc/fuse.conf` for that, so they do without.
        session.set_allow_other(root);
        session.mount().map_err(mount_error)?;
        let server = Arc::new(Server::new(Fuse(store)));
        let config = SyncServingConfig {
            workers,
            blocking: false,
        };
        Ok(Mount(
            SyncFuseServing::new(session, server, config).map_err(other)?,
        ))
    }

    /// Returns when the filesystem is unmounted, by someone else or by `stop`.
    pub fn wait(&self) {
        self.0.wait();
    }

    /// Detaches the filesystem from the tree of files, without waiting for the
    /// programs that still use it.
    pub fn detach(&self) -> io::Result<()> {
        self.0.session().detach().map_err(other)
    }
}
