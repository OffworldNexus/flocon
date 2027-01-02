//! Unmounts a mount of Flocon, and waits until its image is complete and alone.
//!
//! `umount` and `fusermount3 -u` return before Flocon has written its last changes into the
//! image, so they cannot say whether a copy of the image is whole. This does: it unmounts, then
//! waits until no process holds the image, which a store does from its start to the end of its
//! stop, clean or not. Then it checks that no log is left beside the image.
//!
//! No process is named, and no PID is read: a PID can be reused. The mount is found in the mount
//! table by its mount point, it must be a mount of Flocon, and the image is the file that its
//! source names, decoded as `mount::image_of_name` reads it. The lock of that file is what the
//! command waits on, so only the store that serves the file can end the wait. The table is read
//! as bytes: a name that is not UTF-8 in it hides no mount.

use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::info;

use crate::mount::image_of_name;

/// The mount table of this process: one line for each mount, its fields separated by spaces.
const MOUNT_TABLE: &str = "/proc/self/mountinfo";
/// The type of a FUSE mount of Flocon: the subtype `fusermount3` is given, after `fuse.`.
const FLOCON_TYPE: &[u8] = b"fuse.flocon";
/// How many symbolic links are followed to a mount point, before the chain is taken for a loop.
const LINKS: usize = 40;

/// Unmounts `mount_point`, and returns once its image is complete and alone. The error says why
/// it is not, and names the log when the log still holds changes.
pub fn unmount(mount_point: &Path) -> Result<(), String> {
    let mount_point = mount_point_of(mount_point)?;
    let table = fs::read(MOUNT_TABLE).map_err(|e| format!("cannot read {MOUNT_TABLE}: {e}"))?;
    let mounts = parse(&table);
    // The last entry at a mount point is the one on top, which is the one an unmount removes.
    let index = mounts
        .iter()
        .rposition(|m| m.mount_point == mount_point)
        .ok_or_else(|| format!("{} is not mounted", mount_point.display()))?;
    let mount = &mounts[index];
    if mount.fstype != FLOCON_TYPE {
        return Err(format!(
            "{} is not a mount of Flocon",
            mount_point.display()
        ));
    }
    // The same filesystem bound at another place keeps its daemon serving when this mount goes,
    // so the wait below would never end.
    if let Some(other) = mounts
        .iter()
        .enumerate()
        .find(|(i, m)| *i != index && m.dev == mount.dev)
        .map(|(_, m)| &m.mount_point)
    {
        return Err(format!(
            "{} is also mounted at {}: unmounting {} would leave Flocon serving the image there, and Flocon would not stop. Unmount it there first",
            mount_point.display(),
            other.display(),
            mount_point.display()
        ));
    }
    let image = image_of_name(&mount.source);
    let log = log_of(&image);
    let served = File::open(&image).map_err(|e| {
        format!(
            "{} is mounted from {}, which cannot be opened: {e}",
            mount_point.display(),
            image.display()
        )
    })?;
    let held = is_locked(&served)
        .map_err(|e| format!("cannot test the lock of {}: {e}", image.display()))?;
    if !held {
        return Err(format!(
            "no process serves {}, so {} is not a mount of it: a crashed Flocon leaves its mount behind. Remove the mount with fusermount3 -u, then check {}, which holds the changes that are not in the image if it exists, and {} too if a failed flush or sync of the image kept its log there: docs/troubleshooting.md says how",
            image.display(),
            mount_point.display(),
            log.display(),
            crate::store::kept_log(&image).display()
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
    info!(
        "waiting for Flocon to finish the stop of {}",
        image.display()
    );
    // A store holds the lock until its stop has ended, so this waits for the stop, clean or not.
    lock_file(&served, libc::LOCK_EX)
        .map_err(|e| format!("cannot wait for {}: {e}", image.display()))?;
    // A failed flush of the log, or a failed sync of the image, keeps its log under another name, or a copy
    // of it was interrupted (see `store::keep_log`). The image is then not complete, even when the log beside
    // it has been deleted, as a last close may do.
    let kept = crate::store::kept_log(&image);
    if fs::symlink_metadata(&kept).is_ok() {
        return Err(format!(
            "unmounted {}, but {} is not complete: a failed flush of its log, or a failed sync of the image, kept its log as {}. Do not copy the image without that file, and recover from a copy of the image and that file, as docs/troubleshooting.md says",
            mount_point.display(),
            image.display(),
            kept.display()
        ));
    }
    let partial = crate::store::partial_log(&image);
    if fs::symlink_metadata(&partial).is_ok() {
        return Err(format!(
            "unmounted {}, but {} is not complete: a copy of its log was interrupted, and {} is incomplete. Recover from the -wal beside the image, if it exists, and do not use {}, as docs/troubleshooting.md says",
            mount_point.display(),
            image.display(),
            partial.display(),
            partial.display()
        ));
    }
    match fs::metadata(&log) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            info!(
                "unmounted {}: {} is complete",
                mount_point.display(),
                image.display()
            );
            Ok(())
        }
        Err(e) => Err(format!("cannot check {}: {e}", log.display())),
        // A clean stop removes the log, so an empty one that is still there is not a clean stop:
        // another program has the image open, or the stop failed before it logged anything.
        Ok(meta) if meta.len() == 0 => Err(format!(
            "the log {} is empty, and it is still there: another program has the image open, or the stop failed before it logged anything. The image may be whole, but this command cannot tell. If a flush failed, stop here: copy the image and its log as a pair and keep both, and recover from the copy, not the original: docs/durability.md says how, after a failed flush. Otherwise, close the other programs that open the image, read the messages of the mount, mount the image again and run flocon umount. Do not copy {} without its log while the log is there",
            log.display(),
            image.display()
        )),
        Ok(_) => Err(format!(
            "the stop failed: Flocon stopped without folding its log into {}, so the log {} keeps the recent changes: do not copy {} without its log. The reason is in the messages of the mount (--log-file, or the system log). If a flush failed, stop here: copy the image and its log as a pair and keep both, and recover from the copy, not the original: docs/durability.md says how, after a failed flush. Otherwise, close the other programs that open the image, mount the image again and run flocon umount to fold the log",
            image.display(),
            log.display(),
            image.display()
        )),
    }
}

/// The mount point as the mount table names it. A symbolic link is followed first, since the
/// table names the mount point, not the link. Then only the parent is canonicalized, and the name
/// kept: every access to a mount whose daemon is dead fails, its own name included.
fn mount_point_of(arg: &Path) -> Result<PathBuf, String> {
    let mut path = arg.to_owned();
    for _ in 0..LINKS {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&path)
                    .map_err(|e| format!("cannot read the link {}: {e}", path.display()))?;
                path = if target.is_absolute() {
                    target
                } else {
                    parent_of(&path).join(target)
                };
            }
            // A missing name is an error here; a dead mount is not, and is looked up by name.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(format!("cannot open {}: {e}", arg.display()));
            }
            _ => break,
        }
    }
    let Some(name) = path.file_name() else {
        // The root, or a name that ends in `..`: nothing to keep apart from the path itself.
        return path
            .canonicalize()
            .map_err(|e| format!("cannot open {}: {e}", arg.display()));
    };
    let parent = parent_of(&path)
        .canonicalize()
        .map_err(|e| format!("cannot open {}: {e}", arg.display()))?;
    Ok(parent.join(name))
}

/// The directory that holds `path`: the current one, for a bare name.
fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_owned(),
        _ => PathBuf::from("."),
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

/// One mount of the table: where it is, the device it is, its type, and its source as written.
struct Mounted {
    mount_point: PathBuf,
    dev: Vec<u8>,
    fstype: Vec<u8>,
    source: Vec<u8>,
}

/// The mounts of a mount table. A line has its optional fields after the sixth, ended by a lone
/// `-`, and then the type and the source. Lines that do not have these fields are skipped.
fn parse(table: &[u8]) -> Vec<Mounted> {
    table
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let fields: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
            let dash = 6 + fields.get(6..)?.iter().position(|f| *f == &b"-"[..])?;
            Some(Mounted {
                mount_point: PathBuf::from(OsString::from_vec(unescape(fields.get(4)?))),
                dev: fields.get(2)?.to_vec(),
                fstype: fields.get(dash + 1)?.to_vec(),
                source: unescape(fields.get(dash + 2)?),
            })
        })
        .collect()
}

/// The table writes a space, a tab, a newline and a backslash in a name as an octal escape,
/// such as `\040` for a space.
fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        let octal = (field[i] == b'\\')
            .then(|| field.get(i + 1..i + 4))
            .flatten()
            .filter(|digits| digits.iter().all(|c| (b'0'..=b'7').contains(c)))
            .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(field[i]);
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
        let table = b"36 35 0:33 / /mnt/my\\040disk rw,nosuid - fuse.flocon /srv/my\\040image rw\n";
        let mounts = parse(table);
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_point, Path::new("/mnt/my disk"));
        assert_eq!(mounts[0].fstype, b"fuse.flocon");
        assert_eq!(mounts[0].source, b"/srv/my image");
    }

    #[test]
    fn optional_fields_are_skipped_up_to_the_dash() {
        let table = b"37 36 0:34 / /mnt/x rw shared:5 master:1 - fuse.flocon image rw\n";
        let mounts = parse(table);
        assert_eq!(mounts[0].mount_point, Path::new("/mnt/x"));
        assert_eq!(mounts[0].fstype, b"fuse.flocon");
        assert_eq!(mounts[0].source, b"image");
    }

    /// A name that is not UTF-8 in one line hides none of the others.
    #[test]
    fn a_name_that_is_not_utf8_hides_no_mount() {
        let table = b"37 36 0:34 / /mnt/\xff rw - ext4 /dev/sda1 rw\n\
                      36 35 0:33 / /mnt/x rw - fuse.flocon image rw\n";
        let mounts = parse(table);
        assert_eq!(mounts.len(), 2);
        assert!(mounts.iter().any(|m| m.fstype == b"fuse.flocon"));
    }
}
