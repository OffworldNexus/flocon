//! What a program sees when the disk of the host fills up, and what the file holds
//! afterwards. The program is a plain `write`, `fsync` and `close` through a mount
//! of Flocon, and the daemon is killed with SIGKILL before the image is read again.
//!
//! The disk is a tmpfs of 96 MiB, mounted in a private user and mount namespace
//! (`unshare`), so that the shared disk of the machine never fills up.
//!
//! It also holds how a foreground mount of Flocon stops: a clean stop, a stop that
//! cannot fold the log and names the `-wal` it keeps, and a second signal during the
//! close, which gives one outcome line. Those mount, so they are here too.
//!
//! These tests are `#[ignore]`d, because they need a user namespace, a mount and
//! `/dev/fuse`, which CI's unprivileged job does not get (and must not: the
//! repository is public). `cargo test` lists them as ignored, with the reason.
//! `tests/conformance/run` runs them with `--ignored` in its container, against the
//! release binary, and fails if any of them fails. Where that is run, every change
//! to `src/` goes through it.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use flocon::store::{self, Ino, New, Options, ROOT, Store};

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
    on_disk(test, SMALL_DISK, body);
}

/// Same, on a tmpfs of `size` bytes.
fn on_disk(test: &str, size: u64, body: fn(&Path)) {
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
        .arg(size.to_string())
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
        // Owned by whoever runs the tests: a test that is not run as root creates its files in
        // the root directory. As root, that is the owner `mkfs` gives by default.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let (uid, gid) = (uid.to_string(), gid.to_string());
        let out = flocon(&["mkfs", "--uid", &uid, "--gid", &gid, path(&mount.image)]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        mount.start();
        mount
    }

    fn start(&self) {
        // A daemon needs a system log or a log file: the container has no journal.
        let log = self.dir.join("flocon.log");
        let out = flocon(&[
            "--log-file",
            path(&log),
            "mount",
            "--daemonize",
            path(&self.image),
            path(&self.mnt),
        ]);
        report(&out);
        assert!(out.status.success(), "mount failed");
    }

    fn file(&self) -> PathBuf {
        self.mnt.join("f")
    }

    /// The daemons that serve this image.
    fn daemons(&self) -> Vec<i32> {
        daemons_serving(&self.image)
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
        leave_nothing_behind(&self.mnt, &self.image);
    }
}

/// The processes that serve this image: a `mount` of it, daemonized or not.
fn daemons_serving(image: &Path) -> Vec<i32> {
    let image = image.as_os_str().as_encoded_bytes();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let cmd = fs::read(entry.path().join("cmdline")).ok()?;
            let args: Vec<&[u8]> = cmd.split(|&b| b == 0).collect();
            let serves = args.contains(&&b"mount"[..]) && args.iter().any(|a| a.ends_with(image));
            serves.then_some(pid)
        })
        .collect()
}

/// Leaves no mount and no daemon behind: kills the processes that serve the image, and unmounts
/// the mount point. A mount that programs still use is detached lazily, since nothing else would
/// remove it. Anyone may run it: root unmounts directly, the others go through `fusermount3`.
/// It runs when a test ends or fails, so it never panics: a panic in a destructor during a panic
/// aborts the test binary. It waits a little, and gives up after ten seconds.
fn leave_nothing_behind(mnt: &Path, image: &Path) {
    let pids = daemons_serving(image);
    for pid in &pids {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    if mounted_at(mnt) && !unmount_quietly(mnt, false) {
        unmount_quietly(mnt, true);
    }
    let start = Instant::now();
    for pid in &pids {
        while !exited(*pid) && start.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Unmounts `mnt`, and returns whether it worked. `lazy` detaches it while files are open in it.
fn unmount_quietly(mnt: &Path, lazy: bool) -> bool {
    if unsafe { libc::geteuid() } == 0 {
        let Ok(c) = std::ffi::CString::new(mnt.as_os_str().as_encoded_bytes()) else {
            return false;
        };
        let flags = if lazy { libc::MNT_DETACH } else { 0 };
        return unsafe { libc::umount2(c.as_ptr(), flags) } == 0;
    }
    let mut command = Command::new("fusermount3");
    command.arg("-u");
    if lazy {
        command.arg("-z");
    }
    command
        .arg(mnt)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Leaves nothing behind when it is dropped, at the end of a test or during its panic. A test
/// that starts a mount by hand holds one, from before it starts.
struct Leftovers {
    mnt: PathBuf,
    image: PathBuf,
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        leave_nothing_behind(&self.mnt, &self.image);
    }
}

/// Whether the process has exited. A zombie has, as far as the image is concerned:
/// it has let go of its files, and so of the lock. It is not reaped when this test
/// is PID 1 of a container, so its entry may stay.
/// The processes that hold a lock on `file`, from `/proc/locks`, for a failure message.
fn holders_of(file: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = fs::metadata(file) else {
        return "no such file".to_owned();
    };
    let locks = fs::read_to_string("/proc/locks").unwrap_or_default();
    let holders: Vec<String> = locks
        .lines()
        .filter(|line| line.contains(&format!(":{} ", meta.ino())))
        .filter_map(|line| {
            let pid: i32 = line.split_whitespace().nth(4)?.parse().ok()?;
            let cmd = fs::read(format!("/proc/{pid}/cmdline"))
                .map(|c| String::from_utf8_lossy(&c).replace('\0', " "))
                .unwrap_or_default();
            Some(format!("pid {pid} ({cmd})"))
        })
        .collect();
    if holders.is_empty() {
        "no holder in /proc/locks".to_owned()
    } else {
        holders.join(", ")
    }
}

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

/// Room that is left for Flocon beyond what it keeps back, in the test below.
const OPEN_ROOM: u64 = 3 << 20;

/// The writes of an open transaction take their room from the host when the budget
/// is counted again, so a transaction never takes more than the disk has. One MiB
/// of data needs 2 MiB of room (its log, and its image later), so with 3 MiB left
/// the first write is accepted and the next one is refused once the first is in the
/// log. Before the fix, every write was accepted, since the host still counted the
/// room of the open transaction, and the commit then failed for space. Once the
/// accepted writes are committed, a write that fits is accepted again.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn open_transaction_counts_against_the_room() {
    on_small_disk("open_transaction_counts_against_the_room", |dir| {
        let image = dir.join("image");
        store::create(&image, 0o755, 0, 0).unwrap();
        // Before the store starts: it counts the room when it first needs it, and a
        // count taken before the fill would be stale.
        fill(dir, RESERVE + OPEN_ROOM);
        let store = Store::open(&image, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = store.create(ROOT, b"f", &new).unwrap().ino;
        let mib = vec![7u8; 1 << 20];
        let mut accepted = 0u64;
        let mut refusal = None;
        for i in 0..8u64 {
            match store.write_file(ino, i << 20, &mib, false) {
                Ok(()) => accepted += 1,
                Err(e) => {
                    refusal = Some(io::Error::from(e));
                    break;
                }
            }
        }
        println!("open: {accepted} MiB accepted, then {refusal:?}");
        assert_eq!(
            refusal.as_ref().and_then(|e| e.raw_os_error()),
            Some(libc::ENOSPC),
            "the room runs out before 8 MiB are accepted"
        );
        let sync = store.sync().map_err(io::Error::from);
        println!("open: sync {sync:?}");
        assert!(sync.is_ok(), "the accepted writes fit: {sync:?}");
        store
            .write_file(ino, accepted << 20, &[7; 256 << 10], false)
            .expect("a write that fits is accepted after the commit");
        let _ = store.close();
    });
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

/// Through `Store`, with fixed write sizes and no kernel in between. The disk is
/// filled to `RESERVE + SMALL_ROOM` after the store is closed, and the store is
/// reopened, so its room is counted from its first write. A 1 MiB write needs 2 MiB
/// of room and is refused with ENOSPC. The 4 KiB write after it needs 72 KiB, fits,
/// and its sync succeeds. A refusal must not stop the store: after a reopen, the file
/// has its full size, the refused range reads as zeros, and the 4 KiB is intact.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn refused_write_leaves_the_store_running() {
    on_small_disk("refused_write_leaves_the_store_running", |dir| {
        let image = dir.join("image");
        store::create(&image, 0o755, 0, 0).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = {
            let store = Store::open(&image, Options::default()).unwrap();
            let ino = store.create(ROOT, b"f", &new).unwrap().ino;
            store
                .write_file(ino, 0, &[7; 16 * BLOCK], false)
                .expect("the first 16 blocks fit");
            store.sync().expect("the first 16 blocks are synced");
            store.close().unwrap();
            ino
        };
        fill(dir, RESERVE + SMALL_ROOM);
        let store = Store::open(&image, Options::default()).unwrap();
        let large = store
            .write_file(ino, (16 * BLOCK) as u64, &vec![7u8; 1 << 20], false)
            .map_err(io::Error::from);
        println!("store: large write {large:?}");
        assert_eq!(
            errno(&large),
            Some(libc::ENOSPC),
            "a 1 MiB write does not fit in 128 KiB"
        );
        store
            .write_file(ino, SMALL_AT as u64, &[7; 4096], false)
            .expect("a 4 KiB write after the refused one is accepted");
        let sync = store.sync().map_err(io::Error::from);
        println!("store: sync {sync:?}");
        assert!(sync.is_ok(), "the accepted 4 KiB is committed: {sync:?}");
        store.close().unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        let size = store.getattr(ino).unwrap().size;
        assert_eq!(size, (SMALL_AT + 4096) as u64, "the file has its full size");
        let mut buf = Vec::new();
        store
            .read_file(ino, 0, 16 * BLOCK, &mut buf)
            .expect("the synced blocks are read");
        assert!(buf.iter().all(|&b| b == 7), "the synced blocks are intact");
        store
            .read_file(ino, (16 * BLOCK) as u64, SMALL_AT - 16 * BLOCK, &mut buf)
            .expect("the refused range is read");
        assert!(buf.iter().all(|&b| b == 0), "refused data reads as zeros");
        store
            .read_file(ino, SMALL_AT as u64, 4096, &mut buf)
            .expect("the 4 KiB is read");
        assert!(buf.iter().all(|&b| b == 7), "the 4 KiB is intact");
        store.close().unwrap();
    });
}

/// A cut of a block rewrites what is left of it, and needs room for that as a write
/// does. On a disk with less room than the cut needs, the truncation is refused with
/// "No space left on device", the store keeps answering, and nothing is changed. Without
/// the room checked, the rewrite fails in the middle of the transaction, and the store
/// stops with it.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn a_cut_that_needs_room_is_refused_on_a_full_disk() {
    on_small_disk("a_cut_that_needs_room_is_refused_on_a_full_disk", |dir| {
        let image = dir.join("image");
        store::create(&image, 0o755, 0, 0).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = {
            let store = Store::open(&image, Options::default()).unwrap();
            let ino = store.create(ROOT, b"f", &new).unwrap().ino;
            store
                .write_file(ino, 0, &vec![7; store::BLOCK_SIZE], false)
                .expect("one block fits");
            store.sync().expect("the block is synced");
            store.close().unwrap();
            ino
        };
        // Less room than the cut of that block needs, and less than Flocon keeps back.
        fill(dir, 1 << 20);
        let store = Store::open(&image, Options::default()).unwrap();
        let cut = store
            .setattr(
                ino,
                &store::Changes {
                    size: Some(1),
                    ..store::Changes::default()
                },
            )
            .map_err(io::Error::from);
        println!("store: cut {cut:?}");
        assert_eq!(
            errno(&cut),
            Some(libc::ENOSPC),
            "a cut that needs room was not refused"
        );
        assert_eq!(
            store.getattr(ino).expect("the store still answers").size,
            store::BLOCK_SIZE as u64,
            "a refused cut changed the file"
        );
        store.close().expect("the store closes after the refusal");
    });
}

/// An overwrite of bytes that a block already holds changes them where they lie, and
/// needs only the room for the bytes it stores: a block is not cut. On a disk with that
/// room and not the room for a cut of a whole block, it is written.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn an_overwrite_in_place_needs_no_room_for_a_cut_on_a_full_disk() {
    on_small_disk(
        "an_overwrite_in_place_needs_no_room_for_a_cut_on_a_full_disk",
        |dir| {
            let image = dir.join("image");
            store::create(&image, 0o755, 0, 0).unwrap();
            let new = New {
                mode: libc::S_IFREG | 0o644,
                ..New::default()
            };
            let ino = {
                let store = Store::open(&image, Options::default()).unwrap();
                let ino = store.create(ROOT, b"f", &new).unwrap().ino;
                store
                    .write_file(ino, 0, &vec![7; store::BLOCK_SIZE], false)
                    .expect("one block fits");
                store.sync().expect("the block is synced");
                store.close().unwrap();
                ino
            };
            // Room for a 4 KiB write, and less than a cut of the block needs.
            fill(dir, RESERVE + SMALL_ROOM);
            let store = Store::open(&image, Options::default()).unwrap();
            let over = store
                .write_file(ino, 100, &[9; 4096], false)
                .map_err(io::Error::from);
            println!("store: overwrite {over:?}");
            assert!(over.is_ok(), "an overwrite in place was refused: {over:?}");
            let mut buf = Vec::new();
            store
                .read_file(ino, 0, store::BLOCK_SIZE, &mut buf)
                .expect("the file is read");
            assert!(
                buf[100..4196].iter().all(|&b| b == 9),
                "the overwrite did not land"
            );
            assert!(
                buf[..100].iter().chain(&buf[4196..]).all(|&b| b == 7),
                "bytes outside the overwrite changed"
            );
            store.close().expect("the store closes after the overwrite");
        },
    );
}

/// A hole in the middle of a block, or a zeroed range there, rewrites what is left of
/// the block, as a truncation does: on a disk without the room, it is refused with
/// "No space left on device" and the file is unchanged.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn a_hole_that_needs_room_is_refused_on_a_full_disk() {
    on_small_disk("a_hole_that_needs_room_is_refused_on_a_full_disk", |dir| {
        let image = dir.join("image");
        store::create(&image, 0o755, 0, 0).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = {
            let store = Store::open(&image, Options::default()).unwrap();
            let ino = store.create(ROOT, b"f", &new).unwrap().ino;
            store
                .write_file(ino, 0, &vec![7; store::BLOCK_SIZE], false)
                .expect("one block fits");
            store.sync().expect("the block is synced");
            store.close().unwrap();
            ino
        };
        fill(dir, 1 << 20);
        let store = Store::open(&image, Options::default()).unwrap();
        let punch = store
            .fallocate(
                ino,
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                100,
                1,
            )
            .map_err(io::Error::from);
        println!("store: punch {punch:?}");
        assert_eq!(
            errno(&punch),
            Some(libc::ENOSPC),
            "a hole that needs room was not refused"
        );
        let zero = store
            .fallocate(ino, libc::FALLOC_FL_ZERO_RANGE, 200, 1)
            .map_err(io::Error::from);
        println!("store: zero range {zero:?}");
        assert_eq!(
            errno(&zero),
            Some(libc::ENOSPC),
            "a zeroed range that needs room was not refused"
        );
        let attr = store.getattr(ino).expect("the store still answers");
        assert_eq!(
            attr.size,
            store::BLOCK_SIZE as u64,
            "a refused hole changed the size"
        );
        assert_eq!(
            attr.alloc,
            store::BLOCK_SIZE as u64,
            "a refused hole changed the bytes held"
        );
        let mut buf = Vec::new();
        store
            .read_file(ino, 0, store::BLOCK_SIZE, &mut buf)
            .expect("the file is read");
        assert!(
            buf.iter().all(|&b| b == 7),
            "a refused hole changed the data"
        );
        store.close().expect("the store closes after the refusals");
    });
}

/// Synced data, then a clean stop and a fresh daemon, and only then the disk fills
/// up to `RESERVE + SMALL_ROOM`: 128 KiB is left for Flocon beyond what it keeps
/// back. The stop empties the log, so filling the disk before it would leave more
/// room than the test assumes. The fresh daemon counts the room when its first write
/// asks the host, which must therefore come after the fill. Returns the descriptor,
/// open for writing.
fn partial_disk(dir: &Path, mount: &Mount) -> File {
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the disk fills");
    close(file).expect("close after a successful fsync");
    mount.stop();
    mount.start();
    fill(dir, RESERVE + SMALL_ROOM);
    open_for_writing(&mount.file())
}

/// The small write of the partial tests: 4 KiB at `SMALL_AT`, past a gap after the
/// large writes, so that the kernel cannot send both in one request. Needs 72 KiB of
/// room, which the disk has.
fn small_write(file: &File) -> io::Result<()> {
    file.write_all_at(&[7; 4096], SMALL_AT as u64)
}

/// What a partial write leaves: the synced part is intact (checked by
/// `contents_after_restart`), and the bytes after it are the program's data, or zeros
/// where a refused write was. Nothing beyond what the program wrote is there, and no
/// more data than the room held is kept past the synced part.
fn assert_later_bytes(kept: &[u8], synced: usize) {
    assert!(
        kept.len() <= SMALL_AT + 4096,
        "bytes beyond what was written"
    );
    assert!(
        kept[synced..].iter().all(|&b| b == 0 || b == 7),
        "a later byte is neither the program's data nor a hole"
    );
    let data = kept[synced..].iter().filter(|&&b| b == 7).count();
    assert!(
        data <= SMALL_ROOM as usize + 4096,
        "{data} bytes of data are kept past the room of {SMALL_ROOM} bytes"
    );
}

/// Large writes at the end of a disk that has 128 KiB of room, each synced on its own.
/// The kernel chooses the size of its requests, so which of them are refused is not
/// fixed: the test asserts that at least one fsync reports ENOSPC, and that what
/// survives a clean stop and a crash holds no more data past the synced part than
/// the room held, with zeros or the program's data elsewhere. That a smaller write
/// after a refused one is accepted and kept, and that a refusal does not stop later
/// writes, is asserted without the kernel by `refused_write_leaves_the_store_running`.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn partial_write_is_reported_by_fsync() {
    on_small_disk("partial_write_is_reported_by_fsync", |dir| {
        let mount = Mount::new(dir);
        let file = partial_disk(dir, &mount);
        // The kernel chooses the size of its requests: a block can reach Flocon in
        // pieces that fit, so not every block is refused. Each block's fsync says
        // which of them were refused, and at least one must.
        let mut refusals = 0;
        for i in 16..32 {
            assert!(
                write_blocks(&file, i, i + 1).is_empty(),
                "write returns success for block {i}"
            );
            let fsync = file.sync_all();
            println!("partial: fsync of block {i}: {fsync:?}");
            match errno(&fsync) {
                None => {}
                Some(errno) => {
                    assert_eq!(errno, libc::ENOSPC, "fsync reports only the refusal");
                    refusals += 1;
                }
            }
        }
        assert!(
            refusals > 0,
            "the room cannot hold 1 MiB: an fsync reports it"
        );
        small_write(&file).expect("write returns success for the small write");
        let fsync = file.sync_all();
        println!("partial: fsync of the small write {fsync:?}");
        let closed = close(file);
        println!("partial: close {closed:?}");
        // The store is alive: a lookup of a missing name is answered, not refused.
        let absent = fs::metadata(mount.mnt.join("absent"));
        assert_eq!(errno(&absent), Some(libc::ENOENT), "the store did not stop");
        // A clean stop commits the open transaction (`Store::close`, from `destroy`).
        // Without the ballast there is room for that commit.
        fs::remove_file(dir.join("ballast")).unwrap();
        mount.stop();
        mount.start();
        let kept = contents_after_restart(&mount, 16 * BLOCK);
        println!(
            "partial: after the clean stop the file is {} bytes",
            kept.len()
        );
        assert_later_bytes(&kept, 16 * BLOCK);
        // The kept file is the same after a crash: nothing is written in between.
        mount.crash();
        mount.restart();
        let after_crash = contents_after_restart(&mount, 16 * BLOCK);
        assert!(
            after_crash == kept,
            "the file after the crash is the file after the clean stop"
        );
        mount.check();
    });
}

/// The same partial write, closed without an fsync: close flushes what the kernel
/// holds and reports the refusal. The kernel chooses the size of its requests here,
/// so the test does not say which of them are refused, only that some are, and that
/// no more data than the room is kept.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn partial_write_is_reported_by_close() {
    on_small_disk("partial_write_is_reported_by_close", |dir| {
        let mount = Mount::new(dir);
        let file = partial_disk(dir, &mount);
        assert!(
            write_blocks(&file, 16, 32).is_empty(),
            "write returns success for the large writes"
        );
        small_write(&file).expect("write returns success for the small write");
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

/// The large disk of the background copy: the log must reach `WAL_SOFT_FRAMES`,
/// and the batch and the room of the store come on top of it.
const LARGE_DISK: u64 = 192 << 20;
/// Pages of the log from which the copy starts in the background (`WAL_SOFT` in
/// src/store/mod.rs, in pages of 4 KiB). Each frame is one of them.
const WAL_SOFT_FRAMES: u64 = 16 << 10;
/// The batch of the background test: below `COMMIT_BYTES` (12 MiB), so that the
/// transaction stays open until the sync below, and the janitor, which commits an
/// open transaction after a second, does not commit it earlier.
const BATCH_MIB: usize = 11;
/// Room left on the disk when the batch is committed: the commit fits in it, and
/// the copy into the image needs far more.
const LOG_ROOM: u64 = 16 << 20;

/// The write-ahead log of an image, as SQLite names it.
fn log_of(image: &Path) -> PathBuf {
    let mut log = image.as_os_str().to_owned();
    log.push("-wal");
    PathBuf::from(log)
}

/// Frames of the log: a 32-byte header, then a 24-byte header and a 4 KiB page for
/// each frame. The log has no frames when it is absent.
fn log_frames(image: &Path) -> u64 {
    let len = fs::metadata(log_of(image)).map_or(0, |m| m.len());
    len.saturating_sub(32) / (24 + 4096)
}

/// The byte of the file at `at`, in the tests of the copy. It varies with the offset,
/// so that a block which is stale, or swapped with another block, does not match.
fn pattern(at: usize) -> u8 {
    (at as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0x632B_E59B_D9B4_E019)
        .rotate_left(29)
        .to_be_bytes()[0]
}

/// The bytes of the file from `from` to `from + len`, as `pattern` gives them.
fn pattern_at(from: usize, len: usize) -> Vec<u8> {
    (from..from + len).map(pattern).collect()
}

/// After a start: the file holds at least `synced` bytes, and those are the pattern.
fn assert_synced(store: &Store, ino: Ino, synced: usize) {
    let size = store.getattr(ino).unwrap().size as usize;
    assert!(size >= synced, "synced data was cut: {size} < {synced}");
    let mut buf = Vec::new();
    store
        .read_file(ino, 0, synced, &mut buf)
        .expect("the synced bytes are read");
    assert_eq!(buf.len(), synced, "the synced bytes are all read");
    let wrong = buf
        .iter()
        .enumerate()
        .find(|&(at, &b)| b != pattern(at))
        .map(|(at, _)| at);
    assert!(wrong.is_none(), "synced data is wrong at offset {wrong:?}");
}

/// Waits until the store refuses a lookup with ENOSPC: only a stopped store does that.
fn wait_until_store_stopped(store: &Store) {
    let start = Instant::now();
    loop {
        let got = store.getattr(ROOT).map(|_| ()).map_err(io::Error::from);
        if errno(&got) == Some(libc::ENOSPC) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the store did not stop: {got:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Synced data that is only in the log, when the disk fills before the copy into the
/// image. The copy fails for space at a clean stop: `close` reports it, and the log
/// stays beside the image. A start while the disk is still full keeps the data too.
/// After space is freed, a clean stop copies the log: the image has grown, the log is
/// removed, every synced byte is there after a reopen, and `check` passes.
#[test]
#[ignore = "needs a user namespace and a small disk: run by tests/conformance/run"]
fn copy_for_space_at_a_clean_stop_keeps_the_log() {
    on_small_disk("copy_for_space_at_a_clean_stop_keeps_the_log", |dir| {
        let image = dir.join("image");
        store::create(&image, 0o755, 0, 0).unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = store.create(ROOT, b"f", &new).unwrap().ino;
        let synced = 16 * BLOCK;
        store
            .write_file(ino, 0, &pattern_at(0, synced), false)
            .expect("the blocks fit");
        store
            .sync()
            .expect("the blocks are synced: they are in the log, not yet in the image");
        let image_before = image.metadata().unwrap().len();
        assert!(log_frames(&image) > 0, "the synced blocks are in the log");
        fill(dir, 0);
        let closed = store.close().map_err(io::Error::from);
        println!("copy: clean stop, disk full {closed:?}");
        assert_eq!(
            errno(&closed),
            Some(libc::ENOSPC),
            "the copy into the image fails for space"
        );
        assert!(
            log_frames(&image) > 0,
            "the log is kept after the failed copy"
        );
        drop(store);
        assert!(
            log_frames(&image) > 0,
            "the log is kept once the store is dropped"
        );

        let store = Store::open(&image, Options::default())
            .expect("a start while the disk is full opens the image");
        assert_synced(&store, ino, synced);
        let closed = store.close().map_err(io::Error::from);
        println!("copy: clean stop, started while full {closed:?}");
        assert_eq!(errno(&closed), Some(libc::ENOSPC), "the copy fails again");
        assert!(log_frames(&image) > 0, "the log is kept");
        drop(store);

        fs::remove_file(dir.join("ballast")).unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        assert_synced(&store, ino, synced);
        store
            .close()
            .expect("the copy succeeds once the disk has room");
        drop(store);
        assert!(
            image.metadata().unwrap().len() > image_before,
            "the copy grew the image"
        );
        assert_eq!(log_frames(&image), 0, "the log is copied and removed");
        let store =
            Store::open(&image, Options::default()).expect("the image opens after the copy");
        assert_synced(&store, ino, synced);
        store.close().expect("a clean stop with nothing to copy");
        drop(store);
        let out = flocon(&["check", path(&image)]);
        report(&out);
        assert!(out.status.success(), "the image is not consistent");
    });
}

/// The copy that starts in the background, once the log holds `WAL_SOFT_FRAMES`
/// frames. The disk fills after a batch is accepted and before it is committed, so
/// the commit fits in the room left and makes the log large enough. The copy then
/// needs more room than is left, and fails for space while the store runs: the store
/// stops, and the log is kept. The sync of the batch may report the stop, or succeed:
/// either way the commit reached the log before the copy failed, so the whole batch
/// must be there after a start, and so must everything synced before. The rest is as
/// in `copy_for_space_at_a_clean_stop_keeps_the_log`.
#[test]
#[ignore = "needs a user namespace and a larger small disk: run by tests/conformance/run"]
fn copy_for_space_in_the_background_keeps_the_log() {
    on_disk(
        "copy_for_space_in_the_background_keeps_the_log",
        LARGE_DISK,
        |dir| {
            let image = dir.join("image");
            store::create(&image, 0o755, 0, 0).unwrap();
            let store = Store::open(&image, Options::default()).unwrap();
            let new = New {
                mode: libc::S_IFREG | 0o644,
                ..New::default()
            };
            let ino = store.create(ROOT, b"f", &new).unwrap().ino;
            // Synced data, one MiB at a time, until the log is less than ten MiB away
            // from the size at which the copy starts: no copy runs before the batch.
            let mut synced = 0usize;
            let mut per_mib = 0u64;
            while per_mib == 0 || WAL_SOFT_FRAMES.saturating_sub(log_frames(&image)) > 10 * per_mib
            {
                let before = log_frames(&image);
                store
                    .write_file(ino, synced as u64, &pattern_at(synced, 1 << 20), false)
                    .expect("a MiB is accepted while the disk has room");
                store
                    .sync()
                    .expect("a MiB is synced while the disk has room");
                per_mib = log_frames(&image) - before;
                synced += 1 << 20;
            }
            assert!(
                log_frames(&image) < WAL_SOFT_FRAMES,
                "no copy has started before the batch"
            );
            println!(
                "copy: {synced} bytes synced in {} frames, a MiB is {per_mib} frames",
                log_frames(&image)
            );
            for i in 0..BATCH_MIB {
                store
                    .write_file(
                        ino,
                        (synced + (i << 20)) as u64,
                        &pattern_at(synced + (i << 20), 1 << 20),
                        false,
                    )
                    .expect("the batch is accepted while the disk has room");
            }
            fill(dir, LOG_ROOM);
            let sync = store.sync().map_err(io::Error::from);
            println!("copy: sync of the batch once the disk is full {sync:?}");
            assert!(
                log_frames(&image) >= WAL_SOFT_FRAMES,
                "the commit made the log large enough for the copy"
            );
            // Whatever the sync returned, the whole batch is counted: a failed sync may
            // only be a failed copy, and then the commit is in the log. A commit that
            // failed would leave the batch missing, and the check after the start fails.
            if sync.is_err() {
                assert_eq!(errno(&sync), Some(libc::ENOSPC), "the sync fails for space");
            }
            synced += BATCH_MIB << 20;
            wait_until_store_stopped(&store);
            println!("copy: the store stopped: the background copy failed for space");
            let closed = store.close().map_err(io::Error::from);
            println!("copy: clean stop after the failed copy {closed:?}");
            assert_eq!(
                errno(&closed),
                Some(libc::ENOSPC),
                "the clean stop fails too"
            );
            drop(store);
            assert!(log_frames(&image) >= WAL_SOFT_FRAMES, "the log is kept");

            let store = Store::open(&image, Options::default())
                .expect("a start while the disk is full opens the image");
            assert_synced(&store, ino, synced);
            let closed = store.close().map_err(io::Error::from);
            assert_eq!(errno(&closed), Some(libc::ENOSPC), "the copy fails again");
            drop(store);

            fs::remove_file(dir.join("ballast")).unwrap();
            let store = Store::open(&image, Options::default()).unwrap();
            assert_synced(&store, ino, synced);
            store
                .close()
                .expect("the copy succeeds once the disk has room");
            drop(store);
            assert_eq!(log_frames(&image), 0, "the log is copied and removed");
            let store =
                Store::open(&image, Options::default()).expect("the image opens after the copy");
            assert_synced(&store, ino, synced);
            store.close().expect("a clean stop with nothing to copy");
            drop(store);
            let out = flocon(&["check", path(&image)]);
            report(&out);
            assert!(out.status.success(), "the image is not consistent");
        },
    );
}

/// What a stop may take. A stop that cannot fold the log waits out the busy timeout of
/// the store's connections twice, so it is slow, not stuck.
const STOP_PATIENCE: Duration = Duration::from_secs(120);

/// A foreground `flocon mount`, killed when dropped if it still runs.
/// A foreground mount, and what it leaves behind if the test fails before it is stopped. The
/// second field is only held, for its destructor.
struct ForegroundMount(Child, #[allow(dead_code)] Leftovers);

impl Drop for ForegroundMount {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether `mnt` is a mount: it is on another device than its parent directory.
fn is_mount_point(mnt: &Path, parent: &Path) -> bool {
    mnt.metadata().unwrap().dev() != parent.metadata().unwrap().dev()
}

/// Mounts a new image in the foreground, and waits until the mount point is a mount.
/// Returns the process, the mount point and the image.
fn mount_in_foreground(dir: &Path) -> (ForegroundMount, PathBuf, PathBuf) {
    let image = dir.join("image");
    store::create(&image, 0o755, 0, 0).unwrap();
    let mnt = dir.join("mnt");
    fs::create_dir(&mnt).unwrap();
    let child = Command::new(flocon_bin())
        .arg("mount")
        .arg(&image)
        .arg(&mnt)
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let mut mounting = ForegroundMount(child, leftovers);
    let start = Instant::now();
    while !is_mount_point(&mnt, dir) {
        if let Some(status) = mounting.0.try_wait().unwrap() {
            panic!("flocon mount stopped before it mounted: {status}");
        }
        assert!(
            start.elapsed() < STOP_PATIENCE,
            "{} did not mount",
            mnt.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
    (mounting, mnt, image)
}

/// Waits until the mount point is no longer a mount, while the process runs.
fn wait_until_unmounted(mounting: &mut ForegroundMount, mnt: &Path, dir: &Path) {
    let start = Instant::now();
    while is_mount_point(mnt, dir) {
        if let Some(status) = mounting.0.try_wait().unwrap() {
            panic!("flocon mount stopped before it unmounted: {status}");
        }
        assert!(
            start.elapsed() < STOP_PATIENCE,
            "{} stayed mounted",
            mnt.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Sends SIGTERM, the signal that asks a mount to stop.
fn terminate(mounting: &ForegroundMount) {
    unsafe { libc::kill(mounting.0.id() as libc::pid_t, libc::SIGTERM) };
}

/// Waits for the process to end, for at most `STOP_PATIENCE`. Returns its status and
/// what it said on standard error.
fn wait_for_stop(mounting: &mut ForegroundMount) -> (ExitStatus, String) {
    let start = Instant::now();
    let status = loop {
        if let Some(status) = mounting.0.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > STOP_PATIENCE {
            let _ = mounting.0.kill();
            let _ = mounting.0.wait();
            panic!("flocon mount did not stop within {STOP_PATIENCE:?}");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    if let Some(mut pipe) = mounting.0.stderr.take() {
        use std::io::Read;
        pipe.read_to_string(&mut said).unwrap();
    }
    (status, said)
}

/// The line that says how a stop ended. Exactly one line says it, it is the last line
/// of what the process said, and the output has no colour codes.
fn outcome_of_stop(said: &str) -> &str {
    assert!(!said.contains('\u{1b}'), "colour codes in a stop: {said:?}");
    let outcomes: Vec<&str> = said
        .lines()
        .filter(|l| l.contains("stopped cleanly") || l.contains("stop failed"))
        .collect();
    assert_eq!(
        outcomes.len(),
        1,
        "a stop must say how it ended in one line: {said}"
    );
    let last = said.lines().last().unwrap_or_default();
    assert_eq!(
        last, outcomes[0],
        "the line that says how the stop ended is not the last: {said}"
    );
    last
}

/// Leaves frames in the log of an image, and keeps a read open on them. While that read
/// is open, a stop cannot fold the log into the image, as `Store::close` reports. The
/// probe table is created and dropped again, so the schema is as it was.
fn open_read_on_log(image: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(image).unwrap();
    conn.execute_batch("begin; create table probe (x); drop table probe; commit;")
        .unwrap();
    conn.execute_batch("begin; select count(*) from sqlite_master;")
        .unwrap();
    conn
}

/// A foreground mount stopped by SIGTERM ends with one line that says so.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_clean_mount_stop_ends_with_one_line_that_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mounting, _mnt, _image) = mount_in_foreground(dir.path());
    terminate(&mounting);
    let (status, said) = wait_for_stop(&mut mounting);
    assert!(status.success(), "the stop was not clean: {said}");
    let outcome = outcome_of_stop(&said);
    assert!(outcome.contains("stopped cleanly"), "{said}");
}

/// A mount whose image cannot be closed fails its stop. The one line says why, and names
/// the `-wal` that is kept beside the image, as the store resolves the image's name.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_failed_mount_stop_ends_with_one_line_that_names_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mounting, _mnt, image) = mount_in_foreground(dir.path());
    let reader = open_read_on_log(&image);
    terminate(&mounting);
    let (status, said) = wait_for_stop(&mut mounting);
    drop(reader);
    assert!(!status.success(), "a failed stop exited cleanly: {said}");
    let outcome = outcome_of_stop(&said);
    let log = format!("{}-wal", image.canonicalize().unwrap().display());
    assert!(
        outcome.contains("stop failed") && outcome.contains("a reader still uses it"),
        "{said}"
    );
    assert!(
        outcome.contains(&format!("the log is kept at {log}")),
        "the outcome does not name the kept log {log}: {said}"
    );
}

/// A second signal while the first stop is closing the image gives one outcome line, not
/// one for each signal: the second waits for the first stop's answer.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_second_signal_during_the_close_gives_one_outcome_line() {
    let dir = tempfile::tempdir().unwrap();
    let (mut mounting, mnt, image) = mount_in_foreground(dir.path());
    let reader = open_read_on_log(&image);
    terminate(&mounting);
    wait_until_unmounted(&mut mounting, &mnt, dir.path());
    // The close waits for the reader, and the second signal arrives during that wait.
    thread::sleep(Duration::from_millis(500));
    terminate(&mounting);
    let (status, said) = wait_for_stop(&mut mounting);
    drop(reader);
    assert!(!status.success(), "a failed stop exited cleanly: {said}");
    // The second signal must not close the image itself: it waits for the first stop.
    assert!(
        !said.contains("stopping without waiting"),
        "the second signal closed the image: {said}"
    );
    let outcome = outcome_of_stop(&said);
    let log = format!("{}-wal", image.canonicalize().unwrap().display());
    assert!(
        outcome.contains("stop failed") && outcome.contains("a reader still uses it"),
        "{said}"
    );
    assert!(
        outcome.contains(&format!("the log is kept at {log}")),
        "the outcome does not name the kept log {log}: {said}"
    );
}

/// Unmounts a mount point from outside, as an operator does, while the daemon serves it.
fn unmount(mnt: &Path) {
    let c = std::ffi::CString::new(mnt.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::umount2(c.as_ptr(), 0) }, 0, "umount failed");
}

/// Waits until the file holds `needle`, for at most `STOP_PATIENCE`, and returns its text.
fn wait_for_text(path: &Path, needle: &str) -> String {
    let start = Instant::now();
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        assert!(
            start.elapsed() < STOP_PATIENCE,
            "{} never said {needle:?}: {text}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The fields of one datagram of the journal's native protocol. A value that is not a
/// single line is sent as its length and its bytes.
fn journal_fields(datagram: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut fields = Vec::new();
    let mut at = 0;
    while at < datagram.len() {
        let end = datagram[at..].iter().position(|&b| b == b'\n').unwrap() + at;
        let line = &datagram[at..end];
        if let Some(eq) = line.iter().position(|&b| b == b'=') {
            fields.push((
                String::from_utf8_lossy(&line[..eq]).into_owned(),
                line[eq + 1..].to_vec(),
            ));
            at = end + 1;
        } else {
            let len_bytes: [u8; 8] = datagram[end + 1..end + 9].try_into().unwrap();
            let len = u64::from_le_bytes(len_bytes) as usize;
            let value = datagram[end + 9..end + 9 + len].to_vec();
            fields.push((String::from_utf8_lossy(line).into_owned(), value));
            at = end + 9 + len + 1;
        }
    }
    fields
}

/// A daemonized mount whose stop fails writes the failure to the file of `--log-file`,
/// which is where its messages go when there is no system log.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_failed_stop_of_a_daemonized_mount_is_in_the_log_file() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    store::create(&image, 0o755, 0, 0).unwrap();
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let log = dir.path().join("flocon.log");
    let started = Command::new(flocon_bin())
        .env("FLOCON_JOURNAL_SOCKET", "/nonexistent/journal")
        .env("FLOCON_SYSLOG_SOCKET", "/nonexistent/syslog")
        .arg("--log-file")
        .arg(&log)
        .args(["mount", "--daemonize"])
        .arg(&image)
        .arg(&mnt)
        .output()
        .unwrap();
    report(&started);
    assert!(started.status.success(), "the daemon did not start");
    let reader = open_read_on_log(&image);
    unmount(&mnt);
    let text = wait_for_text(&log, "stop failed");
    drop(reader);
    let log_wal = format!("{}-wal", image.canonicalize().unwrap().display());
    assert!(text.contains("a reader still uses it"), "{text}");
    assert!(
        text.contains(&format!("the log is kept at {log_wal}")),
        "{text}"
    );
}

/// The same failed stop, sent to the journal, is an error there: its priority is that of
/// an error (3), not that of an informational message (6).
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_failed_stop_of_a_daemonized_mount_is_an_error_in_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    store::create(&image, 0o755, 0, 0).unwrap();
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let journal_path = dir.path().join("journal");
    let journal = std::os::unix::net::UnixDatagram::bind(&journal_path).unwrap();
    journal.set_read_timeout(Some(STOP_PATIENCE)).unwrap();
    let started = Command::new(flocon_bin())
        .env("FLOCON_JOURNAL_SOCKET", &journal_path)
        .env("FLOCON_SYSLOG_SOCKET", "/nonexistent/syslog")
        .args(["mount", "--daemonize"])
        .arg(&image)
        .arg(&mnt)
        .output()
        .unwrap();
    report(&started);
    assert!(started.status.success(), "the daemon did not start");
    let reader = open_read_on_log(&image);
    unmount(&mnt);
    let mut buf = vec![0u8; 1 << 20];
    let failure = loop {
        let n = journal
            .recv(&mut buf)
            .expect("the journal got no failed stop");
        let fields = journal_fields(&buf[..n]);
        let message = fields
            .iter()
            .find(|(k, _)| k == "MESSAGE")
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
            .unwrap_or_default();
        if message.contains("stop failed") {
            break fields;
        }
    };
    drop(reader);
    let priority = failure
        .iter()
        .find(|(k, _)| k == "PRIORITY")
        .map(|(_, v)| v.clone());
    assert_eq!(
        priority.as_deref(),
        Some(&b"3"[..]),
        "not an error priority"
    );
    assert!(
        failure
            .iter()
            .any(|(k, v)| k == "SYSLOG_IDENTIFIER" && v == b"flocon"),
        "not named flocon"
    );
}

/// The next datagram that holds `needle`, from a fake system log, for at most `STOP_PATIENCE`.
fn datagram_with(socket: &std::os::unix::net::UnixDatagram, needle: &str) -> String {
    socket.set_read_timeout(Some(STOP_PATIENCE)).unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = socket
            .recv(&mut buf)
            .unwrap_or_else(|e| panic!("no datagram holds {needle:?}: {e}"));
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        if text.contains(needle) {
            return text;
        }
    }
}

/// A system log that restarts is a new socket at the same path. The daemon's connection to the
/// old one is dead, so its stop line must be sent again on a new connection, or it is lost.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_restarted_system_log_still_gets_the_stop_line() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("image");
    store::create(&image, 0o755, 0, 0).unwrap();
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let syslog_path = dir.path().join("syslog");
    let first = std::os::unix::net::UnixDatagram::bind(&syslog_path).unwrap();
    let started = Command::new(flocon_bin())
        .env("FLOCON_JOURNAL_SOCKET", "/nonexistent/journal")
        .env("FLOCON_SYSLOG_SOCKET", &syslog_path)
        .args(["mount", "--daemonize"])
        .arg(&image)
        .arg(&mnt)
        .output()
        .unwrap();
    report(&started);
    assert!(started.status.success(), "the daemon did not start");
    drop(first);
    fs::remove_file(&syslog_path).unwrap();
    let second = std::os::unix::net::UnixDatagram::bind(&syslog_path).unwrap();
    unmount(&mnt);
    let text = datagram_with(&second, "stopped cleanly");
    assert!(text.starts_with("<30>flocon["), "{text}");
}

/// What `df -i` shows on a mount, as the kernel passes the answer of `statfs` on: the
/// files in use are the root and the files made, and the numbers left are those above
/// the highest one in use (see `statfs_counts_the_files_and_the_numbers_left`).
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn df_counts_the_files_of_the_image() {
    on_small_disk("df_counts_the_files_of_the_image", |dir| {
        let mount = Mount::new(dir);
        let top = i64::MAX as u64;
        let before = statvfs(&mount.mnt);
        assert_eq!(
            before.f_files - before.f_ffree,
            1,
            "only the root is in use"
        );
        assert_eq!(before.f_files, top);
        fs::write(mount.mnt.join("a"), b"a").unwrap();
        fs::write(mount.mnt.join("b"), b"b").unwrap();
        let after = statvfs(&mount.mnt);
        assert_eq!(
            after.f_files - after.f_ffree,
            3,
            "the root and two files are in use"
        );
        assert_eq!(after.f_files, top);
        mount.check();
    });
}

/// `statvfs` of a path, as `df` asks for it.
fn statvfs(p: &Path) -> libc::statvfs64 {
    let c = std::ffi::CString::new(path(p)).unwrap();
    let mut st: libc::statvfs64 = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::statvfs64(c.as_ptr(), &mut st) },
        0,
        "statvfs {}",
        path(p)
    );
    st
}

/// Whether `mnt` is in the mount table of this process. A mount whose daemon is dead cannot be
/// canonicalized, so its name is taken as it is given then.
fn mounted_at(mnt: &Path) -> bool {
    let shown = mnt.canonicalize().unwrap_or_else(|_| mnt.to_owned());
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|table| {
        table
            .lines()
            .any(|line| line.split(' ').nth(4) == shown.to_str())
    })
}

fn is_mounted(mnt: &Path) -> bool {
    mounted_at(mnt)
}

/// Whether no process holds the lock of the image: a store holds it from its start to the
/// end of its stop. The lock is taken here and given back when the file is closed.
fn image_is_free(image: &Path) -> bool {
    let file = File::open(image).unwrap();
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// The user of the tests that mount as a user who is not root: `nobody` when the tests run as
/// root, as they do in the container. Otherwise they run as the user they have.
fn mounting_user() -> Option<u32> {
    (unsafe { libc::geteuid() } == 0).then_some(65534)
}

/// `flocon` run as `user`, when there is one.
fn flocon_as(user: Option<u32>, args: &[&str]) -> Output {
    let mut command = Command::new(flocon_bin());
    command.args(["--log-level", "warn"]).args(args);
    if let Some(uid) = user {
        command.uid(uid).gid(uid);
    }
    command.output().unwrap()
}

/// `flocon umount` returns 0 only once the mount is gone, the log is folded into the image and
/// no process holds the image: the image is complete, and alone.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_returns_zero_once_the_image_is_complete_and_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the stop");
    drop(file);
    let pids = mount.daemons();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "umount failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Right after the command returns: the daemon may still be exiting, the image must be whole.
    assert!(!is_mounted(&mount.mnt), "the mount is still there");
    assert!(
        !log_of(&mount.image).exists(),
        "the log is not folded into the image"
    );
    assert!(
        image_is_free(&mount.image),
        "a process still holds the image"
    );
    wait_gone(&pids);
    let check = flocon(&["check", path(&mount.image)]);
    report(&check);
    assert!(check.status.success(), "the image is not consistent");
}

/// A stop that cannot fold its log fails, and `flocon umount` says so: it fails, names the log
/// and says not to copy the image without it. The log is kept, and the next mount and umount
/// fold it.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_of_a_failed_stop_fails_and_names_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the stop");
    drop(file);
    let image = fs::canonicalize(&mount.image).unwrap();
    let log = log_of(&image);
    let pids = mount.daemons();
    let reader = open_read_on_log(&image);
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "umount of a failed stop succeeded: {said}"
    );
    assert!(said.contains("stop failed"), "{said}");
    assert!(
        said.contains(&format!("the log {} keeps", log.display())),
        "the message does not name the log {}: {said}",
        log.display()
    );
    assert!(
        said.contains(&format!("do not copy {} without its log", image.display())),
        "the message does not say not to copy the image alone: {said}"
    );
    // Checked while the reader is open: closing the last connection folds the log, and deletes it.
    assert!(log.exists(), "the log is gone: its changes are lost");
    drop(reader);
    wait_gone(&pids);
    assert!(!is_mounted(&mount.mnt), "the failed stop left a mount");
    mount.start();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "the next umount failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!log.exists(), "the next mount did not fold the log");
}

/// A failed sync of the image keeps its log under a second name, and a stop that leaves that name
/// must not look complete: `flocon umount` fails and names the kept file, even though the stop
/// folds and removes the `-wal` beside the image. Here the name is made as a hard link while the
/// image is mounted, which is the state a failed sync leaves behind. The image then stays refused.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_does_not_call_an_image_complete_while_its_kept_log_exists() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the stop");
    drop(file);
    let image = fs::canonicalize(&mount.image).unwrap();
    let log = log_of(&image);
    let kept = PathBuf::from(format!("{}-wal.failed", image.display()));
    fs::hard_link(&log, &kept).expect("the log can get a second name");
    let pids = mount.daemons();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "umount called the image complete while its kept log exists: {said}"
    );
    assert!(
        said.contains(&kept.display().to_string()),
        "the message does not name the kept log {}: {said}",
        kept.display()
    );
    wait_gone(&pids);
    assert!(!is_mounted(&mount.mnt), "the failed umount left a mount");
    assert!(
        !log.exists(),
        "the stop did not fold the log beside the image"
    );
    let check = flocon(&["check", path(&image)]);
    report(&check);
    let refused = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(
        !check.status.success() && refused.contains("kept its log as"),
        "check opened the image while its kept log exists: {refused}"
    );
}

/// A copy of the log that was interrupted leaves its partial name beside the image, and `flocon
/// umount` does not call the image complete while that name exists: it fails, and names the
/// partial copy. Here the name is made as half of the log, while the image is mounted, which is
/// the state an interrupted copy leaves behind. The image then stays refused.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_does_not_call_an_image_complete_while_a_copy_of_its_log_is_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the stop");
    drop(file);
    let image = fs::canonicalize(&mount.image).unwrap();
    let log = log_of(&image);
    let partial = PathBuf::from(format!("{}-wal.failed.partial", image.display()));
    let whole = fs::read(&log).unwrap();
    assert!(!whole.is_empty(), "the log holds the synced blocks");
    fs::write(&partial, &whole[..whole.len() / 2]).unwrap();
    let pids = mount.daemons();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success(),
        "umount called the image complete while a copy of its log is interrupted: {said}"
    );
    assert!(
        said.contains(&partial.display().to_string()),
        "the message does not name the partial copy {}: {said}",
        partial.display()
    );
    wait_gone(&pids);
    assert!(!is_mounted(&mount.mnt), "the failed umount left a mount");
    let check = flocon(&["check", path(&image)]);
    report(&check);
    let refused = String::from_utf8_lossy(&check.stderr).into_owned();
    assert!(
        !check.status.success() && refused.contains("was interrupted"),
        "check opened the image while a copy of its log is interrupted: {refused}"
    );
}

/// A program that still has a file open keeps its mount: `flocon umount` fails, leaves the mount
/// in place with its daemon serving it. Once the program lets go, `flocon umount` succeeds.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_leaves_a_mount_that_programs_use_and_fails() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 4).is_empty());
    let pids = mount.daemons();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    assert!(!out.status.success(), "umount of a busy mount succeeded");
    assert!(is_mounted(&mount.mnt), "a busy mount was detached");
    assert!(
        !mount.daemons().is_empty(),
        "the daemon stopped while the mount is busy"
    );
    assert!(
        fs::metadata(mount.file()).is_ok(),
        "the busy mount does not serve"
    );
    drop(file);
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "umount after the program let go failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_gone(&pids);
    assert!(!is_mounted(&mount.mnt));
}

/// A user who is not root mounts and unmounts with Flocon. When the tests run as root, that user
/// is `nobody`, so the unmount goes through `fusermount3`, as it does for any user.
#[test]
#[ignore = "needs /dev/fuse, fusermount3 and the right to mount: run by tests/conformance/run"]
fn a_user_who_mounted_without_root_can_umount_it() {
    let dir = tempfile::tempdir().unwrap();
    let user = mounting_user();
    let give = |p: &Path| {
        if let Some(uid) = user {
            std::os::unix::fs::chown(p, Some(uid), Some(uid)).unwrap();
        }
    };
    give(dir.path());
    let image = dir.path().join("image");
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    give(&mnt);
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let out = flocon_as(user, &["mkfs", path(&image)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = dir.path().join("flocon.log");
    let out = flocon_as(
        user,
        &[
            "--log-file",
            path(&log),
            "mount",
            "--daemonize",
            path(&image),
            path(&mnt),
        ],
    );
    report(&out);
    assert!(out.status.success(), "the user could not mount");
    let mount = Mount {
        dir: dir.path().to_owned(),
        image: image.clone(),
        mnt: mnt.clone(),
    };
    assert!(is_mounted(&mnt), "the mount is not there");
    let pids = mount.daemons();
    assert!(!pids.is_empty(), "no daemon serves the mount");
    let out = flocon_as(user, &["umount", path(&mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "the user could not umount: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Right after the command returns: the daemon may still be exiting, the image must be whole.
    assert!(!is_mounted(&mnt));
    assert!(image_is_free(&image));
    assert!(!log_of(&image).exists(), "the log is not folded");
    wait_gone(&pids);
}

/// Runs only as the child of `a_test_that_panics_leaves_no_mount_behind`: in a run of its own it
/// passes at once.
#[test]
#[ignore = "run by a_test_that_panics_leaves_no_mount_behind"]
fn panics_after_a_mount_on_purpose() {
    let Some(dir) = std::env::var_os("FLOCON_PANIC_IN") else {
        return;
    };
    let mount = Mount::new(Path::new(&dir));
    assert!(mounted_at(&mount.mnt), "the child did not mount");
    panic!("on purpose: the mount must not outlive this test");
}

/// A test that fails after it mounts leaves neither the mount nor its daemon behind. The child
/// runs the panicking test above, as this user, and the panic is expected.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_test_that_panics_leaves_no_mount_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mnt = dir.path().join("mnt");
    let image = dir.path().join("image");
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "panics_after_a_mount_on_purpose",
            "--ignored",
            "--test-threads=1",
        ])
        .env("FLOCON_PANIC_IN", dir.path())
        .env("FLOCON_BIN", flocon_bin())
        .output()
        .unwrap();
    report(&child);
    assert!(
        !child.status.success(),
        "the child did not panic, so it proved nothing"
    );
    // A child that failed for another reason, before it mounted, would prove nothing either.
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(
        said.contains("panicked") && said.contains("on purpose"),
        "the child did not panic on purpose: {said}"
    );
    assert!(
        !mounted_at(&mnt),
        "the panicking test left its mount behind"
    );
    assert!(
        daemons_serving(&image).is_empty(),
        "the panicking test left its daemon behind"
    );
}

/// Runs `flocon umount` on `mnt` with the messages of every level, and fails the test when it
/// has not returned within `limit`: a command that waits for an image it should not wait for
/// would wait for ever.
fn umount_within(mnt: &Path, limit: Duration) -> Output {
    let mut child = Command::new(flocon_bin())
        .arg("umount")
        .arg(mnt)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("flocon umount did not return within {limit:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

/// The text of a command's output, on both streams.
fn text_of(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The image of a mount whose name has a comma is that image: the mount table keeps the name, so
/// an umount that followed the name with the comma written as `_` would follow `a_b` instead.
/// Another process holds `a_b` here, so that umount would wait for it for ever.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_follows_the_image_whose_name_has_a_comma() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("a,b");
    let other = dir.path().join("a_b");
    store::create(&image, 0o755, 0, 0).unwrap();
    store::create(&other, 0o755, 0, 0).unwrap();
    let held = File::open(&other).unwrap();
    assert_eq!(
        unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "the other image is held by this test"
    );
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let log = dir.path().join("flocon.log");
    let out = flocon(&[
        "--log-file",
        path(&log),
        "mount",
        "--daemonize",
        path(&image),
        path(&mnt),
    ]);
    report(&out);
    assert!(out.status.success(), "mount failed");
    let pids = daemons_serving(&image);
    assert!(!pids.is_empty(), "no daemon serves the image");
    let out = umount_within(&mnt, Duration::from_secs(30));
    report(&out);
    let said = text_of(&out);
    assert!(out.status.success(), "umount failed: {said}");
    assert!(
        said.contains("waiting for"),
        "umount waited without saying so: {said}"
    );
    assert!(!is_mounted(&mnt), "the mount is still there");
    assert!(
        !log_of(&image).exists(),
        "the log of the image is not folded"
    );
    assert!(image_is_free(&image), "a process still holds the image");
    drop(held);
    wait_gone(&pids);
}

/// Runs `body` in a private user and mount namespace, where the test is root, with the directory
/// that `body` gets. The test binary runs again there, with `test` alone.
fn in_a_namespace(test: &str, body: fn(&Path)) {
    if let Some(dir) = std::env::var_os("FLOCON_IN_NAMESPACE") {
        body(Path::new(&dir));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new("unshare")
        .args([
            "-Urm",
            "sh",
            "-c",
            r#"exec "$1" --exact "$2" --ignored --nocapture"#,
            "sh",
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(test)
        .env("FLOCON_IN_NAMESPACE", dir.path())
        .output()
        .expect("unshare is needed: user namespaces must be allowed");
    report(&out);
    assert!(out.status.success(), "{test} failed in its namespace");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("test result: ok. 1 passed; 0 failed"),
        "{test} did not run its body in its namespace"
    );
}

fn bound_elsewhere(dir: &Path) {
    let mount = Mount::new(dir);
    let elsewhere = dir.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let bind = Command::new("mount")
        .arg("--bind")
        .arg(&mount.mnt)
        .arg(&elsewhere)
        .status()
        .unwrap();
    assert!(bind.success(), "the mount cannot be bound elsewhere");
    // Bounded: a umount that waits would leave its daemon, and the heavy lock with it.
    let out = umount_within(&mount.mnt, Duration::from_secs(60));
    report(&out);
    let said = text_of(&out);
    let elsewhere = elsewhere.canonicalize().unwrap();
    assert!(
        !out.status.success(),
        "umount of a bound mount succeeded: {said}"
    );
    assert!(
        said.contains("also mounted at") && said.contains(path(&elsewhere)),
        "the refusal does not name the other mount point: {said}"
    );
    assert!(
        is_mounted(&mount.mnt),
        "the refused umount detached the mount"
    );
    assert!(
        !mount.daemons().is_empty(),
        "the refused umount stopped the daemon"
    );
    let _ = Command::new("umount").arg(&elsewhere).status();
}

/// A mount that is also bound elsewhere stays served by its daemon when it is unmounted here, so
/// the wait would never end: `umount` refuses it, and says where else it is mounted.
#[test]
#[ignore = "needs a user namespace, a mount and /dev/fuse: run by tests/conformance/run"]
fn umount_refuses_a_mount_that_is_also_bound_elsewhere() {
    in_a_namespace(
        "umount_refuses_a_mount_that_is_also_bound_elsewhere",
        bound_elsewhere,
    );
}

/// A mount whose daemon was killed does not answer for its name. `umount` still names the log
/// beside the image, both for the mount point and for a symbolic link to it.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn umount_of_a_dead_mount_names_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 4).is_empty());
    file.sync_all().expect("fsync before the kill");
    drop(file);
    let pids = mount.daemons();
    for pid in &pids {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    wait_gone(&pids);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&mount.mnt, &link).unwrap();
    let log = log_of(&fs::canonicalize(&mount.image).unwrap());
    for target in [mount.mnt.as_path(), link.as_path()] {
        let out = flocon(&["umount", path(target)]);
        report(&out);
        let said = text_of(&out);
        assert!(
            !out.status.success(),
            "umount of a dead mount succeeded: {said}"
        );
        assert!(
            said.contains(path(&log)),
            "umount of {} does not name the log {}: {said}",
            target.display(),
            log.display()
        );
    }
}

/// An idle reader holds no read open, so the stop folds the log, but the reader keeps the empty
/// `-wal` beside the image. That cannot be told from a stop that failed before it logged anything,
/// so `umount` refuses it, and names the empty log. Once the reader lets go, the next mount and
/// umount remove the log.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn an_idle_reader_makes_umount_refuse_the_empty_log() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let file = create(&mount.file());
    assert!(write_blocks(&file, 0, 16).is_empty());
    file.sync_all().expect("fsync before the stop");
    drop(file);
    let image = fs::canonicalize(&mount.image).unwrap();
    let log = log_of(&image);
    let reader = rusqlite::Connection::open(&image).unwrap();
    reader
        .query_row("select count(*) from inode", [], |_| Ok(()))
        .unwrap();
    let pids = mount.daemons();
    let out = umount_within(&mount.mnt, Duration::from_secs(60));
    report(&out);
    let said = text_of(&out);
    assert!(
        !out.status.success(),
        "umount with an idle reader succeeded: {said}"
    );
    assert!(
        said.contains("is empty") && said.contains(&log.display().to_string()),
        "the refusal does not name the empty log {}: {said}",
        log.display()
    );
    // Checked while the reader is open: closing the last connection folds the log and deletes it.
    assert_eq!(
        fs::metadata(&log).map(|m| m.len()).ok(),
        Some(0),
        "the empty log is not there"
    );
    drop(reader);
    wait_gone(&pids);
    mount.start();
    let out = flocon(&["umount", path(&mount.mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "umount after the reader let go failed: {}",
        text_of(&out)
    );
    assert!(!log.exists(), "the next stop left its log");
}

/// A daemon that crashed leaves an empty log when nothing had been written, and whoever holds the
/// image then decides when the wait ends. `umount` must not call the image complete: here another
/// program takes the image while `umount` waits, and the log beside the image is empty.
#[test]
#[ignore = "needs /dev/fuse and the right to mount: run by tests/conformance/run"]
fn a_dead_daemon_and_an_empty_log_are_not_complete() {
    let dir = tempfile::tempdir().unwrap();
    let mount = Mount::new(dir.path());
    let image = fs::canonicalize(&mount.image).unwrap();
    let log = log_of(&image);
    let pids = mount.daemons();
    for pid in &pids {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    wait_gone(&pids);
    // Another program takes the image, as a reader that is open would: umount waits for it.
    let other = File::open(&image).unwrap();
    // The server's lock goes a moment after it is reaped in /proc, so the image is taken once it
    // is free. A holder that stays is named.
    let start = Instant::now();
    while unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the image stays held, against {}",
            holders_of(&image)
        );
        thread::sleep(Duration::from_millis(10));
    }
    let errors = dir.path().join("umount.err");
    let mut child = Command::new(flocon_bin())
        .arg("umount")
        .arg(&mount.mnt)
        .stdout(Stdio::null())
        .stderr(File::create(&errors).unwrap())
        .spawn()
        .unwrap();
    // The wait starts once umount has detached the dead mount: it says so before it waits.
    let start = Instant::now();
    while !fs::read_to_string(&errors).is_ok_and(|said| said.contains("waiting for")) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "umount did not start to wait"
        );
        thread::sleep(Duration::from_millis(20));
    }
    drop(other);
    let status = child.wait().unwrap();
    let said = fs::read_to_string(&errors).unwrap();
    println!("empty log: umount {status}: {said}");
    assert!(
        !status.success(),
        "umount of an empty log succeeded: {said}"
    );
    assert!(
        said.contains("is empty") && said.contains(&log.display().to_string()),
        "the refusal does not name the empty log {}: {said}",
        log.display()
    );
    assert_eq!(
        fs::metadata(&log).map(|m| m.len()).ok(),
        Some(0),
        "the log is not empty, or not there"
    );
}

/// The program that a mount of a user who is not root runs: the real `fusermount3`, behind a
/// wrapper that writes whether `NOTIFY_SOCKET` reached it, and then runs the real one.
fn fusermount_that_records_the_notification(bin: &Path, seen: &Path) {
    let real = std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join("fusermount3"))
                .find(|candidate| candidate.is_file())
        })
        .expect("fusermount3 is needed");
    fs::create_dir(bin).unwrap();
    let wrapper = bin.join("fusermount3");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"${{NOTIFY_SOCKET-absent}}\" >> '{}'\nexec '{}' \"$@\"\n",
            seen.display(),
            real.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A foreground mount says it is ready once the filesystem is mounted, and not before: the
/// message arrives, and the mount point is a mount then. The message does not reach `fusermount3`,
/// which the mount runs. `umount` stops the mount, and the process ends cleanly.
#[test]
#[ignore = "needs /dev/fuse, fusermount3 and the right to mount: run by tests/conformance/run"]
fn a_mount_says_it_is_ready_once_mounted_and_fusermount_does_not_get_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let user = mounting_user();
    let give = |p: &Path| {
        if let Some(uid) = user {
            std::os::unix::fs::chown(p, Some(uid), Some(uid)).unwrap();
        }
    };
    give(dir.path());
    let image = dir.path().join("image");
    let mnt = dir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    give(&mnt);
    let out = flocon_as(user, &["mkfs", path(&image)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _leftovers = Leftovers {
        mnt: mnt.clone(),
        image: image.clone(),
    };
    let bin = dir.path().join("bin");
    let seen = dir.path().join("fusermount.seen");
    fusermount_that_records_the_notification(&bin, &seen);
    give(&bin);
    give(&bin.join("fusermount3"));
    let notify_path = dir.path().join("notify");
    let notify = std::os::unix::net::UnixDatagram::bind(&notify_path).unwrap();
    give(&notify_path);
    notify
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let search = std::env::var("PATH").unwrap_or_default();
    let mut command = Command::new(flocon_bin());
    command
        .arg("mount")
        .arg(&image)
        .arg(&mnt)
        .env("NOTIFY_SOCKET", &notify_path)
        .env("PATH", format!("{}:{search}", bin.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(dir.path().join("flocon.err")).unwrap());
    if let Some(uid) = user {
        command.uid(uid).gid(uid);
    }
    let child = command.spawn().unwrap();
    let mut mounting = ForegroundMount(
        child,
        Leftovers {
            mnt: mnt.clone(),
            image: image.clone(),
        },
    );
    let mut buf = [0u8; 256];
    let n = notify
        .recv(&mut buf)
        .unwrap_or_else(|e| panic!("the mount did not say it is ready: {e}"));
    assert_eq!(&buf[..n], b"READY=1");
    // The mount table, not a stat of the mount point: a mount of another user without `allow_other`
    // refuses the stat even to root.
    assert!(
        mounted_at(&mnt),
        "the mount said it was ready before it was mounted"
    );
    let fusermount = fs::read_to_string(&seen)
        .expect("the mount did not go through fusermount3, so the test proves nothing");
    assert_eq!(
        fusermount.trim(),
        "absent",
        "fusermount3 got the notification socket"
    );
    let out = flocon_as(user, &["umount", path(&mnt)]);
    report(&out);
    assert!(
        out.status.success(),
        "the user could not umount: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (status, _) = wait_for_stop(&mut mounting);
    assert!(status.success(), "the mount did not stop cleanly: {status}");
}
