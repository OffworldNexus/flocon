//! Unmounts a mount of Flocon, and waits until its image is complete and alone.
//!
//! `umount` and `fusermount3 -u` return before Flocon has written its last changes into the
//! image, so they cannot say whether a copy of the image is whole. This does: it unmounts, then
//! waits until no process holds the image, which a store does from its start to the end of its
//! stop, clean or not. Then it checks that the log beside the image is gone.
//!
//! No process is named, and no PID is read: a PID can be reused. The mount is found in the mount
//! table by its mount point, it must be a mount of Flocon, and the image is the file the table
//! names for it. The lock of that file is what the command waits on, so only the store that
//! serves the file can end the wait, and a mount of another image cannot.

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::info;

/// The mount table of this process: one line for each mount, its fields separated by spaces.
const MOUNT_TABLE: &str = "/proc/self/mountinfo";
/// The type of a FUSE mount of Flocon: the subtype `fusermount3` is given, after `fuse.`.
const FLOCON_TYPE: &str = "fuse.flocon";

/// Unmounts `mount_point`, and returns once its image is complete and alone. The error says why
/// it is not, and names the log when the log still holds changes.
pub fn unmount(mount_point: &Path) -> Result<(), String> {
    let mount_point = mount_point
        .canonicalize()
        .map_err(|e| format!("cannot open {}: {e}", mount_point.display()))?;
    let table = std::fs::read_to_string(MOUNT_TABLE)
        .map_err(|e| format!("cannot read {MOUNT_TABLE}: {e}"))?;
    // The last entry at a mount point is the one on top, which is the one an unmount removes.
    let mount = parse(&table)
        .into_iter()
        .rev()
        .find(|m| m.mount_point == mount_point)
        .ok_or_else(|| format!("{} is not mounted", mount_point.display()))?;
    if mount.fstype != FLOCON_TYPE {
        return Err(format!(
            "{} is not a mount of Flocon",
            mount_point.display()
        ));
    }
    let image = mount.source;
    let log = log_of(&image);
    let served = File::open(&image).map_err(|e| {
        format!(
            "{} is mounted from {}, which cannot be opened: {e}. Flocon writes a comma in the name of an image as _, and the mount table keeps that",
            mount_point.display(),
            image.display()
        )
    })?;
    let held = is_locked(&served)
        .map_err(|e| format!("cannot test the lock of {}: {e}", image.display()))?;
    if !held {
        return Err(format!(
            "no process serves {}, so {} is not a mount of it: a crashed Flocon leaves its mount behind. Remove the mount with fusermount3 -u, then check {}, which holds the changes that are not in the image if it exists",
            image.display(),
            mount_point.display(),
            log.display()
        ));
    }
    if let Err(why) = detach(&mount_point) {
        return Err(format!(
            "the unmount failed: {} could not be unmounted ({why}), so Flocon keeps serving {}. Close the programs that use it, and run flocon umount again. Recent changes may be in {}: do not copy {} without its log",
            mount_point.display(),
            image.display(),
            log.display(),
            image.display()
        ));
    }
    // A store holds the lock until its stop has ended, so this waits for the stop, clean or not.
    lock_file(&served, libc::LOCK_EX)
        .map_err(|e| format!("cannot wait for {}: {e}", image.display()))?;
    match log.try_exists() {
        Ok(false) => {
            info!(
                "unmounted {}: {} is complete",
                mount_point.display(),
                image.display()
            );
            Ok(())
        }
        Ok(true) => Err(format!(
            "the stop failed: Flocon stopped without folding its log into {}, so the log {} keeps the recent changes: do not copy {} without its log. The reason is in the messages of the mount (--log-file, or the system log). Mount the image again and run flocon umount to fold the log",
            image.display(),
            log.display(),
            image.display()
        )),
        Err(e) => Err(format!("cannot check {}: {e}", log.display())),
    }
}

/// Unmounts without waiting for the programs that use the mount, so a busy mount stays. Root
/// unmounts directly. Anyone else goes through `fusermount3`, which unmounts only what that user
/// mounted, as the mount itself does.
fn detach(mount_point: &Path) -> Result<(), String> {
    if unsafe { libc::geteuid() } == 0 {
        let c = CString::new(mount_point.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        return if unsafe { libc::umount2(c.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error().to_string())
        };
    }
    let out = Command::new("fusermount3")
        .arg("-u")
        .arg(mount_point)
        .output()
        .map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "cannot unmount without the program fusermount3, which is not installed or not in PATH: install the package fuse3 of your distribution".to_owned()
            } else {
                e.to_string()
            }
        })?;
    if out.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Err(if why.is_empty() {
        out.status.to_string()
    } else {
        why
    })
}

/// Takes the lock of the file with `operation` (`LOCK_EX`, or with `LOCK_NB` to fail at once),
/// retrying when a signal interrupts it.
fn lock_file(file: &File, operation: i32) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Whether another process holds the lock of the file. A free lock is taken and given back.
fn is_locked(file: &File) -> io::Result<bool> {
    match lock_file(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => {
            lock_file(file, libc::LOCK_UN)?;
            Ok(false)
        }
        Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(true),
        Err(e) => Err(e),
    }
}

/// The log that SQLite keeps beside an image, named as the store names it.
fn log_of(image: &Path) -> PathBuf {
    let mut log = image.as_os_str().to_owned();
    log.push("-wal");
    PathBuf::from(log)
}

/// One mount of the table: where it is, its type, and its source.
struct Mounted {
    mount_point: PathBuf,
    fstype: String,
    source: PathBuf,
}

/// The mounts of a mount table. A line has its optional fields after the sixth, ended by a lone
/// `-`, and then the type and the source.
fn parse(table: &str) -> Vec<Mounted> {
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let dash = 6 + fields.get(6..)?.iter().position(|f| *f == "-")?;
            Some(Mounted {
                mount_point: name(fields.get(4)?),
                fstype: (*fields.get(dash + 1)?).to_owned(),
                source: name(fields.get(dash + 2)?),
            })
        })
        .collect()
}

/// A name of the mount table. The table writes a space, a tab, a newline and a backslash as an
/// octal escape, such as `\040` for a space.
fn name(field: &str) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&unescape(field)))
}

fn unescape(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'\\' && i + 4 <= bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 4]).ok())
            .flatten()
            .filter(|digits| digits.bytes().all(|c| (b'0'..=b'7').contains(&c)))
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::parse;

    #[test]
    fn a_name_with_a_space_is_read_as_it_is_named() {
        let mounts =
            parse("36 35 0:33 / /mnt/my\\040disk rw,nosuid - fuse.flocon /srv/my\\040image rw");
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_point, Path::new("/mnt/my disk"));
        assert_eq!(mounts[0].fstype, "fuse.flocon");
        assert_eq!(mounts[0].source, Path::new("/srv/my image"));
    }

    #[test]
    fn optional_fields_are_skipped_up_to_the_dash() {
        let mounts = parse("37 36 0:34 / /mnt/x rw shared:5 master:1 - fuse.flocon image rw");
        assert_eq!(mounts[0].mount_point, Path::new("/mnt/x"));
        assert_eq!(mounts[0].fstype, "fuse.flocon");
        assert_eq!(mounts[0].source, Path::new("image"));
    }
}
