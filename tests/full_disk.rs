//! What a program sees when the disk of the host fills up, and what the file holds
//! afterwards. The program is a plain `write`, `fsync` and `close` through a mount
//! of Flocon, and the daemon is killed with SIGKILL before the image is read again.
//!
//! The disk is a tmpfs of 96 MiB, mounted in a private user and mount namespace
//! (`unshare`), so that the shared disk of the machine never fills up.
//!
//! These tests are `#[ignore]`d, because they need a user namespace, a mount and
//! `/dev/fuse`, which CI's unprivileged job does not get (and must not: the
//! repository is public). `cargo test` lists them as ignored, with the reason.
//! `tests/conformance/run` runs them with `--ignored` in its container, against the
//! release binary, and fails if any of them fails. Where that is run, every change
//! to `src/` goes through it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use flocon::store::{self, New, Options, ROOT, Store};

const SMALL_DISK: u64 = 96 << 20;
const BLOCK: usize = 64 << 10;
/// What Flocon keeps back from a full disk, for its log and for deletions.
const RESERVE: u64 = 64 << 20;
/// Room above `RESERVE` that fits a 4 KiB write (its reservation is 72 KiB) and not
/// a 64 KiB one (192 KiB), so that a large write is refused and a small one after it
/// is accepted.
const SMALL_ROOM: u64 = 128 << 10;
/// Where the small write goes: past a gap after the large one, so that the kernel
/// cannot send both in one request.
const SMALL_AT: usize = 40 * BLOCK;

/// Runs `body` on a small disk. The test binary runs again inside a private user
/// and mount namespace, with a tmpfs of `SMALL_DISK` mounted on a directory, and
/// `body` runs there with that directory.
fn on_small_disk(test: &str, body: fn(&Path)) {
    if let Ok(dir) = std::env::var("FLOCON_SMALL_DISK") {
        body(Path::new(&dir));
        return;
    }
    assert!(
        Path::new("/dev/fuse").exists(),
        "these tests mount Flocon: /dev/fuse is needed"
    );
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new("unshare")
        .args([
            "-Urm",
            "sh",
            "-c",
            r#"mount -t tmpfs -o size="$3" tmpfs "$1" && FLOCON_SMALL_DISK="$1" exec "$2" --exact "$4" --ignored --nocapture"#,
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
    // Without --ignored the inner run skips the body and still exits 0: the one test
    // of the inner run must have passed, or this test has checked nothing.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("test result: ok. 1 passed; 0 failed"),
        "{test} did not run its body on its small disk"
    );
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

/// Whether the process has exited. A zombie has, as far as the image is concerned:
/// it has let go of its files, and so of the lock. It is not reaped when this test
/// is PID 1 of a container, so its entry may stay.
fn exited(pid: i32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

/// Waits until these processes have exited. A process that was killed is gone
/// a moment later, and so is its lock on the image.
fn wait_gone(pids: &[i32]) {
    let start = Instant::now();
    for pid in pids {
        while !exited(*pid) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{pid} does not exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Waits until Flocon refuses a lookup of a name that does not exist with ENOSPC:
/// only a stopped store does that. Each name is new, since the kernel keeps the
/// answers it has got.
fn wait_until_stopped(mount: &Mount) {
    let start = Instant::now();
    for n in 0u32.. {
        let looked = fs::metadata(mount.mnt.join(format!("absent-{n}")));
        if errno(&looked) == Some(libc::ENOSPC) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the store did not stop: {looked:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// The binary under test: the release build that `tests/conformance/run` names with
/// `FLOCON_BIN`, or else this build's.
fn flocon_bin() -> PathBuf {
    std::env::var_os("FLOCON_BIN").map_or_else(
        || PathBuf::from(env!("CARGO_BIN_EXE_flocon")),
        PathBuf::from,
    )
}

fn flocon(args: &[&str]) -> Output {
    Command::new(flocon_bin())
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

/// Hands the pages that the kernel holds to Flocon, as `close` does, without an
/// fsync: closing a duplicate of the descriptor closes the same open file, and
/// flushes it.
fn deliver(file: &File) {
    close(file.try_clone().unwrap()).expect("the pages reach Flocon");
}

/// `close(2)` itself, which is where a program learns what a failed write cost it.
fn close(file: File) -> io::Result<()> {
    if unsafe { libc::close(file.into_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn errno<T>(r: &io::Result<T>) -> Option<i32> {
    r.as_ref().err().and_then(|e| e.raw_os_error())
}

/// After a crash and a restart, what the last successful fsync covered (the first
/// `synced` bytes) is all there. Beyond it, the file may hold later writes in full,
/// in part (zeros where a refused write was), or not at all: a commit that ran in
/// the background may have kept them. Returns the whole file.
fn contents_after_restart(mount: &Mount, synced: usize) -> Vec<u8> {
    let file = File::open(mount.file()).expect("the file is there after the restart");
    let size = file.metadata().unwrap().len() as usize;
    assert!(size >= synced, "fsynced data was cut: {size} < {synced}");
    let mut buf = vec![0u8; size];
    file.read_exact_at(&mut buf, 0).unwrap();
    assert!(
        buf[..synced].iter().all(|&b| b == 7),
        "fsynced data is missing"
    );
    buf
}

/// For the tests where nothing that came after the last successful fsync was
/// committed (every write was refused, or the store stopped on a failed commit):
/// the file is exactly the size that fsync covered.
fn assert_cut_to_synced(mount: &Mount, synced: usize) {
    let size = contents_after_restart(mount, synced).len();
    assert_eq!(size, synced, "the file is cut back to what fsync covered");
}

/// Opens the file for writing, without truncating it.
fn open_for_writing(path: &Path) -> File {
    OpenOptions::new().write(true).open(path).unwrap()
}

/// The disk fills before the program writes. Every write is refused, the fsync
/// reports ENOSPC, and what was fsynced before survives a crash.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn margin_is_reported_by_fsync() {
    on_small_disk("margin_is_reported_by_fsync", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        let other = mount.mnt.join("other");
        let held = create(&other);
        assert!(write_blocks(&held, 0, 1).is_empty());
        held.sync_all().expect("fsync before the disk fills");
        close(held).expect("close after a successful fsync");
        // Exactly what Flocon keeps back. The kernel holds the writes, so write returns
        // success; the refusal comes back from the fsync that sends them.
        fill(dir, RESERVE);
        let writes = write_blocks(&file, 16, 64);
        println!("margin: write errors {writes:?}");
        assert!(writes.is_empty(), "write returns success on a full disk");
        let fsync = file.sync_all();
        println!("margin: fsync {fsync:?}");
        assert_eq!(
            errno(&fsync),
            Some(libc::ENOSPC),
            "the fill must reach the fsync"
        );
        let closed = close(file);
        println!("margin: close {closed:?}");
        fs::remove_file(&other).expect("deleting a file still works on a full disk");
        mount.crash();
        mount.restart();
        assert_cut_to_synced(&mount, 16 * BLOCK);
        mount.check();
    });
}

/// The store itself, without the kernel in between: the commit that finds the disk
/// full reports ENOSPC, and so does every later operation, since the store stops
/// for that reason. The programs of the kernel only see it, through FUSE, where
/// the kernel may report it first.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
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

/// The commit of the open transaction fails because another program took the room
/// that Flocon still had. The pages were delivered before, so no refusal of the
/// kernel comes first: the fsync reports the failed commit, and a lookup of a name
/// that does not exist gives ENOSPC, which only a stopped store does. What was
/// fsynced before survives.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn commit_for_space_reports_enospc() {
    on_small_disk("commit_for_space_reports_enospc", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        assert!(write_blocks(&file, 16, 32).is_empty());
        deliver(&file);
        fill(dir, 0);
        let fsync = file.sync_all();
        println!("commit: fsync {fsync:?}");
        assert_eq!(
            errno(&fsync),
            Some(libc::ENOSPC),
            "the commit failed for space"
        );
        let absent = fs::metadata(mount.mnt.join("absent"));
        println!("commit: lookup of a missing name {absent:?}");
        assert_eq!(
            errno(&absent),
            Some(libc::ENOSPC),
            "the store stopped for space"
        );
        let closed = close(file);
        println!("commit: close {closed:?}");
        mount.crash();
        mount.restart();
        assert_cut_to_synced(&mount, 16 * BLOCK);
        mount.check();
    });
}

/// Writes that Flocon refuses are not lost silently when the file is closed without
/// an fsync: `close` sends the data the kernel still holds, and gets the refusal.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn close_reports_a_refused_write() {
    on_small_disk("close_reports_a_refused_write", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        fill(dir, RESERVE);
        let writes = write_blocks(&file, 16, 32);
        println!("refused: write errors {writes:?}");
        assert!(writes.is_empty(), "write returns success on a full disk");
        let closed = close(file);
        println!("refused: close {closed:?}");
        assert_eq!(
            errno(&closed),
            Some(libc::ENOSPC),
            "close must report the refused writes"
        );
        mount.crash();
        mount.restart();
        assert_cut_to_synced(&mount, 16 * BLOCK);
        mount.check();
    });
}

/// Writes that Flocon accepted are lost when the commit fails later, and `close`
/// cannot know it: it returns success, and the data is gone after a crash. The
/// failure shows only to the operations that come after it.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn close_is_ok_when_the_commit_fails_later() {
    on_small_disk("close_is_ok_when_the_commit_fails_later", |dir| {
        let mount = Mount::new(dir);
        let file = create(&mount.file());
        assert!(write_blocks(&file, 0, 16).is_empty());
        file.sync_all().expect("fsync before the disk fills");
        assert!(write_blocks(&file, 16, 32).is_empty());
        // The pages reach Flocon while there is room: they join the open transaction,
        // which is not committed yet.
        deliver(&file);
        fill(dir, 0);
        let closed = close(file);
        println!("late: close {closed:?}");
        assert!(
            closed.is_ok(),
            "close cannot know about the commit that fails later: {closed:?}"
        );
        wait_until_stopped(&mount);
        mount.crash();
        mount.restart();
        assert_cut_to_synced(&mount, 16 * BLOCK);
        mount.check();
    });
}

/// Synced data, then room for a small write only, then a fresh daemon (it has no
/// room counted, so its first write asks the host) and a new descriptor: blocks
/// 16..32 are written, then 4 KiB at `SMALL_AT`. The kernel holds both, so every
/// write returns success. Returns the descriptor, open.
fn partial_writes(dir: &Path, mount: &Mount) -> File {
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the disk fills");
    close(file).expect("close after a successful fsync");
    fill(dir, RESERVE + SMALL_ROOM);
    mount.stop();
    mount.start();
    let file = open_for_writing(&mount.file());
    let big = write_blocks(&file, 16, 32);
    assert!(big.is_empty(), "write returns success for the large write");
    let small = file.write_all_at(&[7; 4096], SMALL_AT as u64);
    assert!(small.is_ok(), "write returns success for the small write");
    file
}

/// What a partial write leaves: the synced part is intact (checked by
/// `contents_after_restart`), and the bytes after it are the program's data, or zeros
/// where a refused write was. Nothing beyond what the program wrote is there. Which
/// writes are kept depends on the commits and on the kernel's requests, so the test
/// does not fix them.
fn assert_later_bytes(kept: &[u8], synced: usize) {
    assert!(
        kept.len() <= SMALL_AT + 4096,
        "bytes beyond what was written"
    );
    assert!(
        kept[synced..].iter().all(|&b| b == 0 || b == 7),
        "a later byte is neither the program's data nor a hole"
    );
}

/// A large write is refused and a smaller one further on is accepted: the file then
/// has its full size, with zeros where refused data should be. fsync reports the
/// refusal, since the kernel keeps the error of a write it could not flush.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn partial_write_is_reported_by_fsync() {
    on_small_disk("partial_write_is_reported_by_fsync", |dir| {
        let mount = Mount::new(dir);
        let file = partial_writes(dir, &mount);
        let fsync = file.sync_all();
        println!("partial: fsync {fsync:?}");
        assert_eq!(
            errno(&fsync),
            Some(libc::ENOSPC),
            "fsync must report the refused write"
        );
        // The store is alive: a lookup of a missing name is answered, not refused.
        let absent = fs::metadata(mount.mnt.join("absent"));
        assert_eq!(errno(&absent), Some(libc::ENOENT), "the store did not stop");
        // fsync has reported the error already. A close after it may report it again or
        // not: ENOSPC was seen on the host, success in the container. Both are right, and
        // neither is silent.
        let closed = close(file);
        println!("partial: close after the fsync {closed:?}");
        assert!(
            matches!(errno(&closed), None | Some(libc::ENOSPC)),
            "close returns success or ENOSPC: {closed:?}"
        );
        // A clean stop commits the open transaction (`Store::close`, from `destroy`).
        // Without the ballast there is room for that commit, so what Flocon accepted
        // is kept.
        fs::remove_file(dir.join("ballast")).unwrap();
        mount.stop();
        mount.start();
        let kept = contents_after_restart(&mount, 16 * BLOCK);
        println!(
            "partial: after the clean stop the file is {} bytes",
            kept.len()
        );
        assert_later_bytes(&kept, 16 * BLOCK);
        assert_eq!(kept.len(), SMALL_AT + 4096, "the small write is kept");
        assert!(
            kept[SMALL_AT..].iter().all(|&b| b == 7),
            "the small write is kept whole"
        );
        assert!(
            kept[16 * BLOCK..32 * BLOCK].contains(&0),
            "the refused data leaves zeros"
        );
        mount.check();
    });
}

/// The same partial write, closed without an fsync: close flushes what the kernel
/// holds and reports the refusal.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn partial_write_is_reported_by_close() {
    on_small_disk("partial_write_is_reported_by_close", |dir| {
        let mount = Mount::new(dir);
        let file = partial_writes(dir, &mount);
        let closed = close(file);
        println!("partial: close {closed:?}");
        assert_eq!(
            errno(&closed),
            Some(libc::ENOSPC),
            "close must report the refused write"
        );
        mount.crash();
        mount.restart();
        let kept = contents_after_restart(&mount, 16 * BLOCK);
        println!("partial: after the crash the file is {} bytes", kept.len());
        assert_later_bytes(&kept, 16 * BLOCK);
        mount.check();
    });
}
