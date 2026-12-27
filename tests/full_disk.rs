//! What a program sees when the disk of the host fills up, and what the file holds
//! afterwards. The program is a plain `write`, `fsync` and `close` through a mount
//! of Flocon, and the daemon is killed with SIGKILL before the image is read again.
//!
//! The disk is a tmpfs of 96 MiB, mounted in a private user and mount namespace
//! (`unshare`), so that the shared disk of the machine never fills up.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flocon::store::{self, New, Options, ROOT, Store};

const SMALL_DISK: u64 = 96 << 20;
const BLOCK: usize = 64 << 10;
/// What Flocon keeps back from a full disk, for its log and for deletions.
const RESERVE: u64 = 64 << 20;

/// Runs `body` on a small disk. The test binary runs again inside a private user
/// and mount namespace, with a tmpfs of `SMALL_DISK` mounted on a directory, and
/// `body` runs there with that directory.
fn on_small_disk(test: &str, body: fn(&Path)) {
    if let Ok(dir) = std::env::var("FLOCON_SMALL_DISK") {
        body(Path::new(&dir));
        return;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = Command::new("unshare")
        .args([
            "-Urm",
            "sh",
            "-c",
            r#"mount -t tmpfs -o size="$3" tmpfs "$1" && FLOCON_SMALL_DISK="$1" exec "$2" --exact "$4" --nocapture"#,
            "sh",
        ])
        .arg(dir.path())
        .arg(std::env::current_exe().unwrap())
        .arg(SMALL_DISK.to_string())
        .arg(test)
        .output()
        .expect("unshare is needed to make a small disk: user namespaces must be allowed");
    report(&out);
    assert!(out.status.success(), "{test} failed on its small disk");
}

fn report(out: &Output) {
    print!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
}

/// Free bytes of the disk that holds `dir`, as the host counts them.
fn avail(dir: &Path) -> u64 {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0);
    st.f_bavail * st.f_frsize
}

/// Another program fills the disk, until `keep` bytes are free.
fn fill(dir: &Path, keep: u64) {
    let mut ballast = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ballast"))
        .unwrap();
    for block in [1 << 20, 4096] {
        let buf = vec![0u8; block];
        while avail(dir) > keep + block as u64 {
            if ballast.write_all(&buf).is_err() {
                break;
            }
        }
    }
}

/// One mount of Flocon, on the disk of the test.
struct Mount {
    dir: PathBuf,
    image: PathBuf,
    mnt: PathBuf,
}

impl Mount {
    fn new(dir: &Path) -> Mount {
        let mnt = dir.join("mnt");
        fs::create_dir_all(&mnt).unwrap();
        let mount = Mount {
            dir: dir.to_owned(),
            image: dir.join("image"),
            mnt,
        };
        let out = flocon(&["mkfs", path(&mount.image)]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        mount.start();
        mount
    }

    fn start(&self) {
        let out = flocon(&["mount", "--daemonize", path(&self.image), path(&self.mnt)]);
        report(&out);
        assert!(out.status.success(), "mount failed");
    }

    fn file(&self) -> PathBuf {
        self.mnt.join("f")
    }

    /// The daemons that serve this image.
    fn daemons(&self) -> Vec<i32> {
        let image = self.image.as_os_str().as_encoded_bytes();
        fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| {
                let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
                let cmd = fs::read(entry.path().join("cmdline")).ok()?;
                let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
                let serves =
                    args.contains(&&b"mount"[..]) && args.iter().any(|a| a.ends_with(image));
                serves.then_some(pid)
            })
            .collect()
    }

    /// What a crash leaves: the daemon is killed, and the mount is dropped.
    fn crash(&self) {
        let pids = self.daemons();
        for pid in &pids {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        wait_gone(&pids);
        let mnt = std::ffi::CString::new(self.mnt.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::umount2(mnt.as_ptr(), libc::MNT_DETACH) }, 0);
    }

    /// The operator frees the disk, and starts Flocon again.
    fn restart(&self) {
        let _ = fs::remove_file(self.dir.join("ballast"));
        self.start();
    }

    /// Unmounts, and waits until the daemon has let go of the image.
    fn stop(&self) {
        let pids = self.daemons();
        let out = Command::new("umount").arg(&self.mnt).output().unwrap();
        assert!(
            out.status.success(),
            "umount: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        wait_gone(&pids);
    }

    /// The image, as the checker reads it, once nobody serves it.
    fn check(&self) {
        self.stop();
        let out = flocon(&["check", path(&self.image)]);
        report(&out);
        assert!(out.status.success(), "the image is not consistent");
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // After a failed assertion: do not leave a daemon behind. No waiting here:
        // a panic in a destructor aborts the test binary.
        let _ = Command::new("umount").arg(&self.mnt).output();
    }
}

/// Waits until these processes have exited. A process that was killed is gone
/// a moment later, and so is its lock on the image.
fn wait_gone(pids: &[i32]) {
    let start = std::time::Instant::now();
    for pid in pids {
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(20),
                "{pid} does not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn flocon(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flocon"))
        .args(["--log-level", "warn"])
        .args(args)
        .output()
        .unwrap()
}

fn create(path: &Path) -> File {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap()
}

/// Writes blocks `from..to` of the file, as a program does, and returns the
/// errors of `write` (the kernel may report none, while it holds the data).
fn write_blocks(file: &File, from: usize, to: usize) -> Vec<(usize, io::Error)> {
    let block = vec![7u8; BLOCK];
    (from..to)
        .filter_map(|i| {
            file.write_all_at(&block, (i * BLOCK) as u64)
                .err()
                .map(|e| (i, e))
        })
        .collect()
}

/// `close(2)` itself, which is where a program learns what a failed write cost it.
fn close(file: File) -> io::Result<()> {
    if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn errno(r: &io::Result<()>) -> Option<i32> {
    r.as_ref().err().and_then(|e| e.raw_os_error())
}

/// After a crash: the first `len` bytes of the file are the ones that were
/// fsynced, and they are all there.
fn assert_synced_survives(mount: &Mount, len: usize) {
    let file = File::open(mount.file()).expect("the file is there after the restart");
    let size = file.metadata().unwrap().len();
    assert!(
        size >= len as u64,
        "size {size}, but {len} bytes were fsynced"
    );
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, 0).unwrap();
    assert!(buf.iter().all(|&b| b == 7), "fsynced data is missing");
}

/// The disk fills while the program writes. The fsync that follows the writes
/// refuses with ENOSPC, the blocks fsynced before the fill survive a crash, and
/// the image stays consistent.
#[test]
fn margin_is_reported_by_fsync() {
    on_small_disk("margin_is_reported_by_fsync", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        // Exactly what Flocon keeps back: every write is then refused, whatever the
        // timing of the commits. (With room above it, the data of the open transaction
        // is not counted against that room, so the writes may still be committed.)
        fill(dir, RESERVE);
        let writes = write_blocks(&file, 16, 64);
        let fsync = file.sync_all();
        println!("margin: write errors {writes:?}, fsync {fsync:?}");
        assert_eq!(
            errno(&fsync),
            Some(libc::ENOSPC),
            "the fill must reach the fsync"
        );
        let closed = close(file);
        println!("margin: close {closed:?}");
        mount.crash();
        mount.restart();
        assert_synced_survives(&mount, 16 * BLOCK);
        mount.check();
    });
}

/// The store itself, without the kernel in between: the commit that finds the disk
/// full reports ENOSPC, and so does every later operation, since the store stops
/// for that reason. The programs of the kernel only see it, through FUSE, where
/// the kernel may report it first.
#[test]
fn store_reports_enospc_once_a_commit_fails_for_space() {
    on_small_disk(
        "store_reports_enospc_once_a_commit_fails_for_space",
        |dir| {
            let image = dir.join("image");
            store::create(&image, 0o755, 0, 0).unwrap();
            let store = Store::open(&image, Options::default()).unwrap();
            let file = New {
                mode: libc::S_IFREG | 0o644,
                ..New::default()
            };
            let ino = store.create(ROOT, b"f", &file).unwrap().ino;
            store.write_file(ino, 0, &[7; 16 * BLOCK], false).unwrap();
            store.sync().unwrap();
            store
                .write_file(ino, (16 * BLOCK) as u64, &[7; 16 * BLOCK], false)
                .unwrap();
            fill(dir, 0);
            let sync = store.sync().map_err(io::Error::from);
            println!("store: sync {sync:?}");
            assert_eq!(
                errno(&sync),
                Some(libc::ENOSPC),
                "the commit failed for space"
            );
            let attr = store.getattr(ino).map(|_| ()).map_err(io::Error::from);
            println!("store: getattr {attr:?}");
            assert_eq!(
                errno(&attr),
                Some(libc::ENOSPC),
                "the store stopped for space"
            );
            let _ = store.close();
        },
    );
}

/// Another program takes the rest of the disk while Flocon still has room in
/// its reserve, so the commit of the open transaction fails. The fsync reports
/// ENOSPC, every later fsync fails too, and what was fsynced before survives.
#[test]
fn commit_for_space_reports_enospc() {
    on_small_disk("commit_for_space_reports_enospc", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        assert!(write_blocks(&file, 16, 32).is_empty());
        fill(dir, 0);
        let writes = write_blocks(&file, 32, 64);
        let fsync = file.sync_all();
        println!("commit: write errors {writes:?}, fsync {fsync:?}");
        assert_eq!(
            errno(&fsync),
            Some(libc::ENOSPC),
            "the commit failed for space"
        );
        // The kernel reports the failure to the descriptor that fsynced, and drops
        // the data it could not write: a fresh descriptor's fsync may return success
        // without reaching Flocon. An operation that does reach it must say why it
        // refuses.
        let created = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(mount.mnt.join("g"))
            .map(|_| ());
        println!("commit: create after the failure {created:?}");
        assert_eq!(
            errno(&created),
            Some(libc::ENOSPC),
            "an operation after the failure must say the disk is full"
        );
        let closed = close(file);
        println!("commit: close {closed:?}");
        mount.crash();
        mount.restart();
        assert_synced_survives(&mount, 16 * BLOCK);
        mount.check();
    });
}
