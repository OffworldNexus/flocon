//! Tells the service manager that a server is ready, in systemd's notification protocol.
//!
//! A unit of `Type=notify` starts the units that depend on it only once its process sends
//! `READY=1` to the socket that `NOTIFY_SOCKET` names. A mount sends it once the filesystem is
//! mounted, a virtio-fs server once its socket listens. Nothing is sent when the start failed,
//! and nothing without the variable: outside systemd the program runs as it did before.
//!
//! The variable is removed from the environment at once. A mount runs `fusermount3`, which
//! inherits the environment, and it has no use for the socket of the service manager.

use std::env;
use std::ffi::OsString;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;

use tracing::error;

const VARIABLE: &str = "NOTIFY_SOCKET";

/// The socket of the service manager, if there is one.
pub struct Notify(Option<OsString>);

impl Notify {
    /// Takes `NOTIFY_SOCKET` out of the environment.
    ///
    /// # Safety
    ///
    /// The process must have one thread: removing a variable while another thread reads the
    /// environment is undefined behaviour. `main` calls it first, before anything starts a thread.
    pub unsafe fn take() -> Notify {
        let socket = env::var_os(VARIABLE).filter(|s| !s.is_empty());
        // SAFETY: the caller guarantees that no other thread runs.
        unsafe { env::remove_var(VARIABLE) };
        Notify(socket)
    }

    /// Says `READY=1`. A failure is logged and the server goes on: the service manager then
    /// gives up on the start by its own timeout, and the message says why.
    pub fn ready(&self) {
        let Some(socket) = &self.0 else { return };
        if let Err(e) = send(socket.as_bytes(), b"READY=1") {
            error!("cannot tell the service manager that flocon is ready: {e}");
        }
    }
}

/// Sends `message` to the socket named `name`. A name that starts with `@` is an abstract
/// socket, which systemd writes that way.
fn send(name: &[u8], message: &[u8]) -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    match name.strip_prefix(b"@") {
        Some(abstract_name) => {
            let addr = SocketAddr::from_abstract_name(abstract_name)?;
            socket.send_to_addr(message, &addr)?;
        }
        None => {
            socket.send_to(message, Path::new(std::ffi::OsStr::from_bytes(name)))?;
        }
    }
    Ok(())
}
