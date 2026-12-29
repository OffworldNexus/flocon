//! Mounts an image on this machine.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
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

/// The name of a mount's source, which the mount table shows, for the image at `image`. The
/// mount options split at commas, and a conversion to text alters a name that is not UTF-8, so
/// each byte that is not a letter, a digit, `.`, `_`, `-` or `/` is written as `%` and two hex
/// digits. `image_of_name` reads the path back, so that `umount` follows the image itself.
pub(crate) fn name_of_image(image: &Path) -> String {
    let mut name = String::new();
    for &byte in image.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b'/' => {
                name.push(char::from(byte))
            }
            _ => name.push_str(&format!("%{byte:02X}")),
        }
    }
    name
}

/// The path that `name_of_image` wrote as `name`. A `%` that is not followed by two hex digits
/// is taken as it is: `name_of_image` never writes one.
pub(crate) fn image_of_name(name: &[u8]) -> PathBuf {
    let mut path = Vec::with_capacity(name.len());
    let mut i = 0;
    while i < name.len() {
        let hex = name.get(i + 1..i + 3).and_then(|digits| {
            let high = (*digits.first()? as char).to_digit(16)?;
            let low = (*digits.get(1)? as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        });
        match (name[i], hex) {
            (b'%', Some(byte)) => {
                path.push(byte);
                i += 3;
            }
            (byte, _) => {
                path.push(byte);
                i += 1;
            }
        }
    }
    PathBuf::from(OsString::from_vec(path))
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
        let name = name_of_image(image);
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::{image_of_name, name_of_image};

    /// The names of the mount table hold no comma, and are ASCII; each one reads back as its
    /// path, whatever the path holds: commas, percent signs, spaces, backslashes, bytes that are
    /// not UTF-8.
    #[test]
    fn a_name_has_no_comma_and_reads_back_as_the_path() {
        let paths: [&[u8]; 7] = [
            b"/d/a,b",
            b"/d/a_b",
            b"/d/100%",
            b"/d/back\\slash",
            b"/d/sp ace\nnew",
            "/d/caf\u{e9}".as_bytes(),
            b"/d/\xff\xfe",
        ];
        for bytes in paths {
            let path = Path::new(OsStr::from_bytes(bytes));
            let name = name_of_image(path);
            assert!(name.is_ascii(), "{name}");
            assert!(!name.contains(','), "{name}");
            assert_eq!(image_of_name(name.as_bytes()), path, "{name}");
        }
    }

    /// A percent sign that is not an escape is taken as it is.
    #[test]
    fn a_percent_sign_without_two_hex_digits_is_taken_as_it_is() {
        assert_eq!(image_of_name(b"/d/a%zz%4"), Path::new("/d/a%zz%4"));
    }
}
