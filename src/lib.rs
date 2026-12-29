//! Flocon: a filesystem in a single SQLite file.
//!
//! [`store`] is the filesystem itself: inodes, directories, file data, and the
//! rules that keep them consistent and durable. It knows nothing about FUSE.
//! [`fuse`] translates the FUSE protocol to it, and [`mount`] and [`virtiofs`]
//! are the two ways of receiving that protocol: from the host's kernel, or from
//! the kernel of a virtual machine.

pub mod fuse;
pub mod mount;
pub mod store;
pub mod unmount;
pub mod virtiofs;
