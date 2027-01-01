//! `flocon virtiofs` never deletes a file that is not a socket, whatever path it
//! is given. Run through the command line, as an operator runs it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, symlink};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Barrier, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use flocon::store::{Options, Store};
use vhost::vhost_user::message::VhostUserProtocolFeatures;
use vhost::vhost_user::{Frontend, VhostUserFrontend};
use vhost::{VhostBackend, VhostUserMemoryRegionInfo, VringConfigData};
use vmm_sys_util::eventfd::{EFD_NONBLOCK, EventFd};

const FLOCON: &str = env!("CARGO_BIN_EXE_flocon");
const PATIENCE: Duration = Duration::from_secs(20);

/// Tests run in parallel. A child forked while a listener is open keeps a copy of
/// it until it executes, and the socket then accepts connections after the test
/// has dropped its own copy. Binding and forking therefore take this lock.
static FORKING: Mutex<()> = Mutex::new(());

fn forking() -> MutexGuard<'static, ()> {
    FORKING.lock().unwrap_or_else(|e| e.into_inner())
}

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn image_in(dir: &Path) -> PathBuf {
    let image = dir.join("image");
    let status = {
        let _forking = forking();
        Command::new(FLOCON)
            .arg("mkfs")
            .arg(&image)
            .status()
            .unwrap()
    };
    assert!(status.success(), "mkfs failed");
    image
}

/// A socket that nobody listens on: what an earlier run leaves behind.
fn stale_socket(path: &Path) {
    {
        let _forking = forking();
        drop(UnixListener::bind(path).unwrap());
    }
    assert!(fs::symlink_metadata(path).unwrap().file_type().is_socket());
    assert!(UnixStream::connect(path).is_err());
}

/// The lock of a socket path, taken as another server would take it: `<socket>.lock`,
/// held until the returned file is dropped.
fn hold_lock(socket: &Path) -> fs::File {
    let mut name = socket.as_os_str().to_owned();
    name.push(".lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(name)
        .unwrap();
    // SAFETY: flock takes a descriptor and no pointers, and `file` is open for the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "the test could not take the lock");
    file
}

/// A `flocon virtiofs` that is waiting for a virtual machine. Killed when dropped.
struct Serving(Child);

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(image: &Path, socket: &Path) -> Child {
    spawn_with_notify(image, socket, None)
}

/// `spawn`, with `NOTIFY_SOCKET` set to `notify` when there is one, as systemd sets it.
fn spawn_with_notify(image: &Path, socket: &Path, notify: Option<&OsStr>) -> Child {
    let _forking = forking();
    let mut command = Command::new(FLOCON);
    command
        .arg("virtiofs")
        .arg(image)
        .arg(socket)
        .env_remove("NO_COLOR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(notify) = notify {
        command.env("NOTIFY_SOCKET", notify);
    }
    command.spawn().unwrap()
}

/// The socket that receives what a server sends to its service manager, bound in `dir`, and the
/// value of `NOTIFY_SOCKET` that names it: a path, or an abstract name, which systemd writes with
/// a leading `@`.
fn bind_notify(dir: &Path, abstract_name: bool) -> (UnixDatagram, OsString) {
    if abstract_name {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let socket = UnixDatagram::bind_addr(&addr).unwrap();
        (socket, format!("@{name}").into())
    } else {
        let path = dir.join("notify");
        (UnixDatagram::bind(&path).unwrap(), path.into_os_string())
    }
}

/// The next message that the server sent to its service manager, for at most `PATIENCE`.
fn next_notification(notify: &UnixDatagram) -> String {
    notify.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut buf = [0u8; 1024];
    let n = notify
        .recv(&mut buf)
        .expect("the server did not tell its service manager that it is ready");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// What `flocon virtiofs` said, and how it ended. No status: it was still
/// serving after the patience, and it was killed.
struct Run {
    status: Option<ExitStatus>,
    stderr: String,
    socket: PathBuf,
}

impl Run {
    fn assert_refused(&self) {
        self.assert_refused_because("not a socket");
    }

    fn assert_refused_because(&self, reason: &str) {
        let refused = self.status.is_some_and(|s| !s.success());
        assert!(
            refused,
            "flocon virtiofs did not refuse {}: it kept serving",
            self.socket.display()
        );
        assert!(
            self.stderr.contains(reason),
            "refused, but without saying why: {}",
            self.stderr
        );
    }
}

fn run(image: &Path, socket: &Path) -> Run {
    let mut child = spawn(image, socket);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() > PATIENCE {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    Run {
        status,
        stderr,
        socket: socket.to_owned(),
    }
}

fn assert_contents(path: &Path, expected: &[u8]) {
    let actual = fs::read(path).ok();
    assert!(
        actual.as_deref() == Some(expected),
        "{} was changed or deleted",
        path.display()
    );
}

fn assert_symlink(path: &Path) {
    let kind = fs::symlink_metadata(path).unwrap().file_type();
    assert!(
        kind.is_symlink(),
        "{} is no longer a symlink",
        path.display()
    );
}

fn wait_until_serving(serving: &mut Serving, socket: &Path) {
    let start = Instant::now();
    while UnixStream::connect(socket).is_err() {
        if let Some(status) = serving.0.try_wait().unwrap() {
            panic!("flocon virtiofs stopped before it served: {status}");
        }
        assert!(
            start.elapsed() < PATIENCE,
            "flocon virtiofs did not listen on {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A machine connects and gets an answer: the server serves, it is not only bound.
/// The machine is returned, still connected: the test decides when it leaves.
fn assert_serves(socket: &Path) -> Frontend {
    let path = socket.to_owned();
    let (done, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let answer =
            Frontend::connect(&path, 1).and_then(|machine| machine.get_features().map(|_| machine));
        let _ = done.send(answer);
    });
    let answer = answered
        .recv_timeout(PATIENCE)
        .expect("the server did not answer a machine");
    answer.unwrap_or_else(|e| panic!("the server did not answer a machine: {e:?}"))
}

fn stop(serving: &mut Serving) {
    unsafe { libc::kill(serving.0.id() as libc::pid_t, libc::SIGTERM) };
    let status = serving.0.wait().unwrap();
    assert!(
        status.success(),
        "flocon virtiofs did not stop cleanly: {status}"
    );
}

/// What a stop may take. A stop that cannot fold the log waits out the busy timeout of
/// the store's connections twice, so it is slow, not stuck.
const STOP_PATIENCE: Duration = Duration::from_secs(120);

/// Stops the server with SIGTERM, and waits for it, for at most `STOP_PATIENCE`.
/// Returns its status and what it said.
fn stop_and_read(serving: &mut Serving) -> (ExitStatus, String) {
    unsafe { libc::kill(serving.0.id() as libc::pid_t, libc::SIGTERM) };
    let start = Instant::now();
    let status = loop {
        if let Some(status) = serving.0.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > STOP_PATIENCE {
            let _ = serving.0.kill();
            let _ = serving.0.wait();
            panic!("flocon virtiofs did not stop within {STOP_PATIENCE:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut said = String::new();
    if let Some(mut pipe) = serving.0.stderr.take() {
        use std::io::Read;
        pipe.read_to_string(&mut said).unwrap();
    }
    (status, said)
}

/// The line that says how a stop ended. Exactly one line says it, it is the last
/// line of what the process said, and the output has no colour codes.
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

/// A clean stop ends with one line that says so.
#[test]
fn a_clean_stop_ends_with_one_line_that_says_so() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let (status, said) = stop_and_read(&mut serving);
    assert!(status.success(), "the stop was not clean: {said}");
    let outcome = outcome_of_stop(&said);
    assert!(outcome.contains("stopped cleanly"), "{said}");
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

/// A stop that cannot fold the log fails, and its one line says why. It names the `-wal`
/// that is kept, and the socket, which stays in place as the reference says of a failed stop.
#[test]
fn a_failed_stop_ends_with_one_line_that_gives_the_reason() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let reader = open_read_on_log(&image);
    let (status, said) = stop_and_read(&mut serving);
    drop(reader);
    assert!(!status.success(), "a failed stop exited cleanly: {said}");
    let outcome = outcome_of_stop(&said);
    assert!(
        outcome.contains("stop failed") && outcome.contains("a reader still uses it"),
        "{said}"
    );
    let log = format!("{}-wal", image.canonicalize().unwrap().display());
    assert!(
        outcome.contains(&format!("the log is kept at {log}")),
        "the outcome does not name the kept log {log}: {said}"
    );
    assert!(
        outcome.contains("left in place"),
        "the outcome does not say what became of the socket: {said}"
    );
    assert!(
        fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket()),
        "the socket of a failed stop was removed"
    );
}

/// The image is served through a link. SQLite keeps the `-wal` beside the file the link
/// leads to, so a failed stop names that log, not one beside the link.
#[test]
fn a_failed_stop_names_the_log_beside_the_file_a_link_leads_to() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let link = scratch.path().join("link");
    symlink(&image, &link).unwrap();
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&link, &socket));
    wait_until_serving(&mut serving, &socket);
    let reader = open_read_on_log(&image);
    let (status, said) = stop_and_read(&mut serving);
    drop(reader);
    assert!(!status.success(), "a failed stop exited cleanly: {said}");
    let outcome = outcome_of_stop(&said);
    let log = format!("{}-wal", image.canonicalize().unwrap().display());
    assert!(
        outcome.contains(&format!("the log is kept at {log}")),
        "the outcome does not name the log beside the image: {said}"
    );
    assert!(
        !outcome.contains(&format!("{}-wal", link.display())),
        "the outcome names a log beside the link: {said}"
    );
}

#[test]
fn refuses_the_image_given_as_its_own_socket() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let before = fs::read(&image).unwrap();
    let refusal = run(&image, &image);
    assert_contents(&image, &before);
    refusal.assert_refused();
}

#[test]
fn refuses_a_hard_link_to_the_image() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let alias = scratch.path().join("alias");
    fs::hard_link(&image, &alias).unwrap();
    let before = fs::read(&image).unwrap();
    let refusal = run(&image, &alias);
    assert_contents(&image, &before);
    assert_contents(&alias, &before);
    refusal.assert_refused();
}

#[test]
fn refuses_a_symlink_to_the_image() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let link = scratch.path().join("link");
    symlink(&image, &link).unwrap();
    let before = fs::read(&image).unwrap();
    let refusal = run(&image, &link);
    assert_contents(&image, &before);
    assert_symlink(&link);
    refusal.assert_refused();
}

#[test]
fn refuses_a_regular_file() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let notes = scratch.path().join("notes");
    fs::write(&notes, b"keep me").unwrap();
    let refusal = run(&image, &notes);
    assert_contents(&notes, b"keep me");
    refusal.assert_refused();
}

#[test]
fn refuses_a_symlink_to_a_stale_socket() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let target = scratch.path().join("stale.sock");
    stale_socket(&target);
    let link = scratch.path().join("link.sock");
    symlink(&target, &link).unwrap();
    let refusal = run(&image, &link);
    assert_symlink(&link);
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_socket()
    );
    refusal.assert_refused();
}

#[test]
fn replaces_a_stale_socket_left_by_an_earlier_run() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    stale_socket(&socket);
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let _machine = assert_serves(&socket);
    stop(&mut serving);
}

/// Another `flocon virtiofs` serves the socket. The second one is refused, the
/// socket stays, and the first one still serves a machine: the probe that
/// refused it was taken by the first one as a machine that left at once.
#[test]
fn refuses_a_socket_another_process_serves() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let other = scratch.path().join("other");
    fs::create_dir(&other).unwrap();
    let other_image = image_in(&other);
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let refusal = run(&other_image, &socket);
    assert!(
        fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket()
    );
    refusal.assert_refused_because("another process listens on");
    assert!(
        serving.0.try_wait().unwrap().is_none(),
        "the first flocon virtiofs stopped"
    );
    let _machine = assert_serves(&socket);
    stop(&mut serving);
}

/// A listener whose queue of pending connections is full: its server is busy, and
/// a connect to it would wait. The queue holds one connection, which nobody accepts.
/// The command must refuse, not wait for it.
#[test]
fn refuses_a_socket_whose_queue_is_full() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("busy.sock");
    let listener = {
        let _forking = forking();
        UnixListener::bind(&socket).unwrap()
    };
    // SAFETY: the descriptor is that of a listening socket, open while `listener` lives.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let _queued = UnixStream::connect(&socket).unwrap();
    let refusal = run(&image, &socket);
    assert!(
        fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket()
    );
    refusal.assert_refused_because("cannot tell whether");
}

/// A machine is connected to the first server while a second one is started on the
/// same socket. The second is refused, and the machine is served all the same.
#[test]
fn refuses_a_socket_while_a_machine_is_connected() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let other = scratch.path().join("other");
    fs::create_dir(&other).unwrap();
    let other_image = image_in(&other);
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let machine = Frontend::connect(&socket, 1).unwrap();
    machine.get_features().unwrap();
    let refusal = run(&other_image, &socket);
    refusal.assert_refused_because("another process listens on");
    machine.get_features().unwrap();
    drop(machine);
    let _machine = assert_serves(&socket);
    stop(&mut serving);
}

/// Two servers start at once on a stale socket. Both find it stale, and the check and
/// the removal are not one step: without a lock, one removes the socket the other has
/// just bound. Exactly one must bind, the other must be refused, and the socket of the
/// one that bound must still be a live listener. Repeated: the interleaving is the
/// scheduler's.
#[test]
fn two_starts_at_once_on_a_stale_socket_leave_one_listener() {
    let scratch = scratch();
    let socket = scratch.path().join("flocon.sock");
    for _ in 0..200 {
        stale_socket(&socket);
        // The racing binds create listeners, so they run under the lock that keeps a
        // fork from copying one (see `FORKING`). The racers take the lock of the path
        // themselves: that is what is under test.
        let _forking = forking();
        let start = Arc::new(Barrier::new(2));
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let (start, path) = (start.clone(), socket.clone());
                std::thread::spawn(move || {
                    start.wait();
                    flocon::virtiofs::bind(&path)
                })
            })
            .collect();
        let mut winners = Vec::new();
        let mut refusals = Vec::new();
        for racer in racers {
            match racer.join().unwrap() {
                Ok(bound) => winners.push(bound),
                Err(e) => refusals.push(e),
            }
        }
        assert_eq!(
            winners.len(),
            1,
            "{} servers bound the socket",
            winners.len()
        );
        assert_eq!(refusals.len(), 1);
        let refusal = refusals.pop().unwrap();
        assert_eq!(
            refusal.kind(),
            std::io::ErrorKind::AddrInUse,
            "the other server was refused for the wrong reason: {refusal}"
        );
        let (bound, listener) = winners.pop().unwrap();
        assert!(
            UnixStream::connect(&socket).is_ok(),
            "the socket of the server that bound does not listen"
        );
        bound.remove();
        drop(listener);
    }
}

/// Another process holds the lock of the socket path, as a server that is starting or
/// stopping there would. The command waits a while for it, then refuses and says why.
/// The socket is not touched.
#[test]
fn refuses_a_socket_whose_lock_another_process_holds() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    stale_socket(&socket);
    let held = hold_lock(&socket);
    let refusal = run(&image, &socket);
    drop(held);
    refusal.assert_refused_because("held by another process");
    assert!(
        fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket()),
        "the socket was removed although its lock was held"
    );
}

/// A server stops while another process holds the lock of its socket path. Its exit
/// cannot take the lock, so it leaves the socket in place with a warning, and it still
/// ends with status 0: the stop does not stall behind the lock.
#[test]
fn stopping_while_the_lock_is_held_leaves_the_socket_and_exits_cleanly() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let held = hold_lock(&socket);
    stop(&mut serving);
    drop(held);
    assert!(
        fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket()),
        "the socket was removed although its lock was held"
    );
}

/// A server stops after its socket was taken away and another server bound the path.
/// The stop must leave the other server's socket: a socket is removed only when it is
/// the one this server made.
#[test]
fn stopping_keeps_the_socket_of_a_server_that_replaced_it() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let other = scratch.path().join("other");
    fs::create_dir(&other).unwrap();
    let other_image = image_in(&other);
    let socket = scratch.path().join("flocon.sock");
    let mut first = Serving(spawn(&image, &socket));
    wait_until_serving(&mut first, &socket);
    fs::remove_file(&socket).unwrap();
    let mut second = Serving(spawn(&other_image, &socket));
    wait_until_serving(&mut second, &socket);
    stop(&mut first);
    assert!(
        fs::symlink_metadata(&socket).is_ok_and(|m| m.file_type().is_socket()),
        "the second server's socket was removed by the first one's stop"
    );
    let _machine = assert_serves(&socket);
    stop(&mut second);
}

/// SIGTERM arrives as the machine leaves. The server must still end with status 0,
/// whichever of the two it handles first. Repeated: the order is the scheduler's.
#[test]
fn stopping_while_a_machine_leaves_exits_cleanly() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    for _ in 0..20 {
        let mut serving = Serving(spawn(&image, &socket));
        wait_until_serving(&mut serving, &socket);
        let machine = assert_serves(&socket);
        drop(machine);
        stop(&mut serving);
    }
    assert_eq!(
        flocon::store::check::check(&image).unwrap(),
        Vec::<String>::new()
    );
}

/// The number of request queues is not an option: the device always offers 63 beside
/// the urgent one, and the machine sets its own number in QEMU. Flocon must refuse
/// the old option rather than take it and serve with another count.
#[test]
fn has_no_queues_option() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = {
        let _forking = forking();
        Serving(
            Command::new(FLOCON)
                .args(["virtiofs", "--queues", "4"])
                .arg(&image)
                .arg(&socket)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let start = Instant::now();
    let status = loop {
        if let Some(status) = serving.0.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > PATIENCE {
            panic!("flocon virtiofs accepted --queues, and kept serving");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = serving.0.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(!status.success(), "flocon virtiofs accepted --queues");
    assert!(
        stderr.contains("--queues"),
        "refused, but not because of --queues: {stderr}"
    );
}

/// The device offers 64 queues: the urgent one and 63 for requests. QEMU asks the
/// device how many there are, and takes any number up to that for the machine. Each
/// queue has a thread, and all of them stop with the server.
#[test]
fn offers_63_request_queues_beside_the_urgent_one() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let mut machine = assert_serves(&socket);
    let features = machine.get_features().unwrap();
    machine.set_features(features).unwrap();
    machine
        .set_protocol_features(VhostUserProtocolFeatures::MQ)
        .unwrap();
    assert_eq!(machine.get_queue_num().unwrap(), 64);
    stop(&mut serving);
}

fn descriptors(pid: u32) -> usize {
    fs::read_dir(format!("/proc/{pid}/fd")).unwrap().count()
}

/// Each machine gets a daemon of its own in the server, with threads and descriptors
/// for its queues. A daemon that leaves a descriptor open after the machine has gone
/// costs the server one more for each machine, and a long-running server runs out.
/// The count is taken while a machine is connected, when that machine's daemon is the
/// only one alive: the descriptors of earlier machines must be gone by then.
#[test]
fn keeps_its_descriptors_as_machines_come_and_go() {
    const MACHINES: usize = 20;
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let pid = serving.0.id();
    let first = {
        let machine = assert_serves(&socket);
        let count = descriptors(pid);
        drop(machine);
        count
    };
    for _ in 0..MACHINES {
        drop(assert_serves(&socket));
    }
    let machine = assert_serves(&socket);
    let last = descriptors(pid);
    stop(&mut serving);
    drop(machine);
    assert_eq!(
        last,
        first,
        "the server keeps {} descriptors for {MACHINES} machines",
        last - first
    );
}

#[test]
fn keeps_a_file_that_replaces_the_socket_while_serving() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    fs::remove_file(&socket).unwrap();
    fs::write(&socket, b"keep me").unwrap();
    stop(&mut serving);
    assert_contents(&socket, b"keep me");
}

/// `serve` returns when its store has been closed while a machine is connected.
/// That return must not delete a file that was given to the socket path in the
/// meantime: the listener must not remove the path when it is dropped.
#[test]
fn a_close_keeps_a_file_that_replaced_the_socket() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let store = Store::open(&image, Options::default()).unwrap();
    let served = store.clone();
    let path = socket.clone();
    let (done, exited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(flocon::virtiofs::serve(served, &path, 1));
    });
    let start = Instant::now();
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break stream;
        }
        assert!(start.elapsed() < PATIENCE, "serve did not listen");
        std::thread::sleep(Duration::from_millis(20));
    };
    fs::remove_file(&socket).unwrap();
    fs::write(&socket, b"keep me").unwrap();
    store.close().unwrap();
    drop(stream);
    let result = exited
        .recv_timeout(PATIENCE)
        .expect("serve did not return after the machine left");
    assert!(
        result.is_ok(),
        "serve failed after its store closed: {result:?}"
    );
    assert_contents(&socket, b"keep me");
}

/// A machine leaves after the store was closed, as when SIGTERM arrives while the
/// machine disconnects. `close` has committed and flushed everything that was
/// acknowledged, so the server ends cleanly: a sync of the closed store would fail
/// with `EIO`, and that failure would make `flocon virtiofs` exit with status 1.
#[test]
fn a_machine_that_leaves_after_the_close_is_not_an_error() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let store = Store::open(&image, Options::default()).unwrap();
    let served = store.clone();
    let path = socket.clone();
    let (done, exited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(flocon::virtiofs::serve(served, &path, 1));
    });
    let start = Instant::now();
    let stream = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break stream;
        }
        assert!(start.elapsed() < PATIENCE, "serve did not listen");
        std::thread::sleep(Duration::from_millis(20));
    };
    store.close().unwrap();
    drop(stream);
    let result = exited
        .recv_timeout(PATIENCE)
        .expect("serve did not return after the machine left");
    assert!(
        result.is_ok(),
        "serve failed after the store was closed: {result:?}"
    );
    assert_eq!(
        flocon::store::check::check(&image).unwrap(),
        Vec::<String>::new()
    );
}

/// Log rotation is truncation: `SIGHUP` means stop, so the log is cut back in place. The
/// messages that come after it are written at its new end, with no gap.
///
/// The test waits for the start message, and does not connect to the socket to wait for
/// the server. A machine that connects and leaves makes the server log "waiting" a second
/// time, a few milliseconds after the first; that second message could come after the
/// truncation and be kept in the log.
#[test]
fn a_log_file_truncated_while_serving_gets_the_next_messages_at_its_end() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let log = scratch.path().join("flocon.log");
    let child = {
        let _forking = forking();
        Command::new(FLOCON)
            .arg("--log-file")
            .arg(&log)
            .arg("virtiofs")
            .arg(&image)
            .arg(&socket)
            .env_remove("NO_COLOR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut serving = Serving(child);
    // The start message is logged once the socket is bound and listening.
    let start = Instant::now();
    while !fs::read_to_string(&log).is_ok_and(|t| t.contains("waiting for a virtual machine")) {
        if let Some(status) = serving.0.try_wait().unwrap() {
            panic!("flocon virtiofs stopped before it served: {status}");
        }
        assert!(
            start.elapsed() < PATIENCE,
            "the log file has no start message"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::File::create(&log).unwrap();
    let (status, said) = stop_and_read(&mut serving);
    assert!(status.success(), "the stop was not clean: {said}");
    let kept = fs::read(&log).unwrap();
    assert!(!kept.contains(&0), "a gap of zeros before the new messages");
    let kept = String::from_utf8(kept).unwrap();
    assert!(kept.contains("stopped cleanly"), "{kept}");
    assert!(
        !kept.contains("waiting for"),
        "the truncated message came back: {kept}"
    );
}

/// A server that runs under a service manager says that it is ready once its socket listens. The
/// message comes after the socket exists: a machine connects as soon as it arrives. It is sent
/// to a path, and to an abstract name.
#[test]
fn says_it_is_ready_once_its_socket_listens() {
    for abstract_name in [false, true] {
        let scratch = scratch();
        let image = image_in(scratch.path());
        let socket = scratch.path().join("flocon.sock");
        let (notify, value) = bind_notify(scratch.path(), abstract_name);
        let mut serving = Serving(spawn_with_notify(&image, &socket, Some(&value)));
        assert_eq!(next_notification(&notify).trim_end(), "READY=1");
        assert!(
            UnixStream::connect(&socket).is_ok(),
            "{} is not listening when the server says it is ready (abstract name: {abstract_name})",
            socket.display()
        );
        let machine = assert_serves(&socket);
        drop(machine);
        stop(&mut serving);
    }
}

/// A server that cannot start does not say that it is ready. A missing image fails the start
/// after the socket is bound, and nothing is sent.
#[test]
fn does_not_say_it_is_ready_when_it_cannot_start() {
    let scratch = scratch();
    let (notify, value) = bind_notify(scratch.path(), false);
    let image = scratch.path().join("missing.flocon");
    let socket = scratch.path().join("flocon.sock");
    let mut child = spawn_with_notify(&image, &socket, Some(&value));
    let status = child.wait().unwrap();
    assert!(!status.success(), "the server started without its image");
    notify.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 1024];
    assert!(
        notify.recv(&mut buf).is_err(),
        "the server said it was ready although its start failed"
    );
    assert!(!socket.exists(), "the failed start left its socket behind");
}

/// The queue the test plays a machine's request queue on, and its size.
const QUEUE: usize = 1;
const QUEUE_SIZE: u16 = 16;
/// The guest memory of a machine the test plays: a file the server maps. Its queue is at
/// the addresses below, and the request's buffer is at `BUFFER`.
const GUEST_MEMORY: u64 = 0x10000;
const DESC: u64 = 0x0;
const AVAIL: u64 = 0x1000;
const USED: u64 = 0x2000;
const BUFFER: u64 = 0x3000;
/// Where the machine maps its guest memory. Any address will do, as the vring addresses use it.
const MAPPED_AT: u64 = 0x7000_0000;

/// The guest memory of the machine, which the server maps: a file. The queue is set up
/// in it as a machine sets it up, and `put_request` writes the request.
fn guest_memory(scratch: &Path) -> fs::File {
    let memory = tempfile::tempfile_in(scratch).unwrap();
    memory.set_len(GUEST_MEMORY).unwrap();
    memory
}

/// One request in the queue, as the guest writes it: one descriptor of 16 bytes, and one
/// entry in the available ring. The server answers it, whatever it says of it.
fn put_request(memory: &fs::File) {
    memory.write_all_at(&BUFFER.to_le_bytes(), DESC).unwrap();
    memory.write_all_at(&16u32.to_le_bytes(), DESC + 8).unwrap();
    memory.write_all_at(&1u16.to_le_bytes(), AVAIL + 2).unwrap();
}

/// The index of the used ring: how many requests the server has answered.
fn answered(memory: &fs::File) -> u16 {
    let mut idx = [0u8; 2];
    memory.read_exact_at(&mut idx, USED + 2).unwrap();
    u16::from_le_bytes(idx)
}

/// Where the rings of a queue are, as addresses in the guest memory the machine maps. The
/// descriptor table is always at `DESC`.
#[derive(Clone, Copy)]
struct Rings {
    avail: u64,
    used: u64,
}

/// Rings the server can write to: the ones a request is answered in.
const GOOD_RINGS: Rings = Rings {
    avail: AVAIL,
    used: USED,
};

/// A machine sets its connection up as QEMU does, with the guest memory, and sets the
/// queue up with its eventfds. The queue is not enabled: the caller enables it when it
/// means the queue to run.
fn start_queue(
    machine: &mut Frontend,
    memory: &fs::File,
    rings: Rings,
    kick: &EventFd,
    call: &EventFd,
) {
    machine.set_owner().unwrap();
    let features = machine.get_features().unwrap();
    machine.set_features(features).unwrap();
    machine
        .set_protocol_features(VhostUserProtocolFeatures::MQ)
        .unwrap();
    let region = VhostUserMemoryRegionInfo {
        guest_phys_addr: 0,
        memory_size: GUEST_MEMORY,
        userspace_addr: MAPPED_AT,
        mmap_offset: 0,
        mmap_handle: memory.as_raw_fd(),
    };
    machine.set_mem_table(&[region]).unwrap();
    start_vring(machine, rings, kick, call);
}

/// Sets the queue up on a connection that is set up already, as QEMU does on a reset. The
/// queue's next request is at 0, where a stop left it. Not enabled: see `start_queue`.
fn start_vring(machine: &mut Frontend, rings: Rings, kick: &EventFd, call: &EventFd) {
    let config = VringConfigData {
        queue_max_size: QUEUE_SIZE,
        queue_size: QUEUE_SIZE,
        flags: 0,
        desc_table_addr: MAPPED_AT + DESC,
        used_ring_addr: MAPPED_AT + rings.used,
        avail_ring_addr: MAPPED_AT + rings.avail,
        log_addr: None,
    };
    machine.set_vring_num(QUEUE, QUEUE_SIZE).unwrap();
    machine.set_vring_base(QUEUE, 0).unwrap();
    machine.set_vring_addr(QUEUE, &config).unwrap();
    machine.set_vring_call(QUEUE, call).unwrap();
    machine.set_vring_kick(QUEUE, kick).unwrap();
}

/// A machine that resets while it writes. It puts one request in its queue, kicks the
/// server, and stops the queue at once, as QEMU does on a reset (`GET_VRING_BASE`). Whether
/// the server has taken the request by then is up to the scheduler. The machine leaves.
fn machine_stops_its_queue_with_a_request_pending(socket: &Path, memory: &fs::File) {
    let mut machine = Frontend::connect(socket, 2).unwrap();
    put_request(memory);
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_queue(&mut machine, memory, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    machine.get_vring_base(QUEUE).unwrap();
}

/// Machines stop their queues with a request pending, one after another, and leave. The
/// server must still serve the next machine, and say little about the stopped queues.
/// Whether a request is taken before its queue stops is up to the scheduler, so the test
/// repeats. A worker that spins on a stopped queue never ends when its machine leaves, and
/// no machine is served after it.
#[test]
fn a_machine_that_stops_its_queue_with_a_request_pending_does_not_stall_the_server() {
    const MACHINES: usize = 50;
    // Each machine wakes its queue thread with two kicks, the device's own (`Queue::wake`)
    // and the machine's: two passes at most. The pass that takes the request can say "not
    // ready" twice, when the stop lands before the next take in `drain`, which looks once
    // more after running the request. The other pass can say it once. Three per machine,
    // then. A spin says it without end.
    const PER_MACHINE: usize = 3;
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    // The server's messages are counted as they come, and not kept: a spinning server
    // writes a great many of them.
    let stderr = serving.0.stderr.take().unwrap();
    let not_ready = std::thread::spawn(move || {
        BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .filter(|line| line.contains("not ready"))
            .count()
    });
    wait_until_serving(&mut serving, &socket);
    let memory = tempfile::tempfile_in(scratch.path()).unwrap();
    memory.set_len(GUEST_MEMORY).unwrap();
    for _ in 0..MACHINES {
        // A machine waits for every answer of the server, with no limit of its own: a server
        // that does not answer must fail the test, not stall it.
        let (path, memory) = (socket.clone(), memory.try_clone().unwrap());
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            machine_stops_its_queue_with_a_request_pending(&path, &memory);
            let _ = done.send(());
        });
        if let Err(e) = finished.recv_timeout(PATIENCE) {
            panic!("a machine could not stop its queue ({e}): the server does not answer it");
        }
    }
    let machine = assert_serves(&socket);
    drop(machine);
    stop(&mut serving);
    let not_ready = not_ready.join().unwrap();
    assert!(
        not_ready <= PER_MACHINE * MACHINES,
        "the server said {not_ready} times that a queue is not ready, for {MACHINES} machines"
    );
}

/// A machine stops its queue with a request in it that nothing has taken, and starts it
/// again on the same connection, as after a reset. The guest sends no kick: the request
/// came while the queue was stopped, and nothing kicks for it again. The server must
/// answer it all the same, or the guest's filesystem waits for it for ever.
#[test]
fn a_request_left_in_a_stopped_queue_is_answered_when_the_queue_starts_again() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let memory = guest_memory(scratch.path());
    put_request(&memory);
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    // The first start is not enabled, so nothing runs the queue: a start that is enabled
    // wakes the queue thread by the device's own kick, and a stop could race that.
    start_queue(&mut machine, &memory, GOOD_RINGS, &kick, &call);
    // Stopped before anything kicked: the request is not taken.
    machine.get_vring_base(QUEUE).unwrap();
    assert_eq!(answered(&memory), 0, "a stopped queue answered its request");
    // The second start has a kick of its own, which nothing has written to. Only the
    // device's wake, made when the queue starts, can run the queue.
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_vring(&mut machine, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(
            start.elapsed() < PATIENCE,
            "the request was not answered after its queue started again"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(machine);
    stop(&mut serving);
}

/// The machine gives its kick before its call. The server answers the request while there
/// is no call, and the call comes after the answer. The answer's interrupt must still reach
/// the machine: the machine's call is signalled when it is given.
#[test]
fn an_answer_given_before_its_call_is_still_interrupted() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    wait_until_serving(&mut serving, &socket);
    let memory = guest_memory(scratch.path());
    put_request(&memory);
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    machine.set_owner().unwrap();
    let features = machine.get_features().unwrap();
    machine.set_features(features).unwrap();
    machine
        .set_protocol_features(VhostUserProtocolFeatures::MQ)
        .unwrap();
    let region = VhostUserMemoryRegionInfo {
        guest_phys_addr: 0,
        memory_size: GUEST_MEMORY,
        userspace_addr: MAPPED_AT,
        mmap_offset: 0,
        mmap_handle: memory.as_raw_fd(),
    };
    machine.set_mem_table(&[region]).unwrap();
    let config = VringConfigData {
        queue_max_size: QUEUE_SIZE,
        queue_size: QUEUE_SIZE,
        flags: 0,
        desc_table_addr: MAPPED_AT + DESC,
        used_ring_addr: MAPPED_AT + USED,
        avail_ring_addr: MAPPED_AT + AVAIL,
        log_addr: None,
    };
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    machine.set_vring_num(QUEUE, QUEUE_SIZE).unwrap();
    machine.set_vring_base(QUEUE, 0).unwrap();
    machine.set_vring_addr(QUEUE, &config).unwrap();
    machine.set_vring_kick(QUEUE, &kick).unwrap();
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(start.elapsed() < PATIENCE, "the request was not answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    machine.set_vring_call(QUEUE, &call).unwrap();
    // A request with a reply: the server has handled the call before it answers.
    machine.get_features().unwrap();
    assert!(
        call.read().is_ok(),
        "the answer given before the call was not interrupted"
    );
    drop(machine);
    stop(&mut serving);
}

/// The lines the server logs, sent as they come, so that a test can wait for one of them.
/// Takes the server's stderr: a test that uses this does not read it otherwise.
fn log_lines(serving: &mut Serving) -> std::sync::mpsc::Receiver<String> {
    let stderr = serving.0.stderr.take().unwrap();
    let (sent, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = sent.send(line);
        }
    });
    lines
}

/// Reads the server's lines until one has `text`, and gives that line. When none has it
/// within the patience, it gives the lines read meanwhile.
fn wait_for_log(
    lines: &std::sync::mpsc::Receiver<String>,
    text: &str,
) -> Result<String, Vec<String>> {
    let mut seen = Vec::new();
    loop {
        match lines.recv_timeout(PATIENCE) {
            Ok(line) if line.contains(text) => return Ok(line),
            Ok(line) => seen.push(line),
            Err(_) => return Err(seen),
        }
    }
}

/// Waits until the server has read the kick of a queue. The kick is polled, not read: a
/// read would take the kick from the server.
fn wait_until_kick_is_read(kick: &EventFd) {
    let start = Instant::now();
    loop {
        let mut pending = libc::pollfd {
            fd: kick.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pending` is one pollfd, and the kick is open while `kick` lives. A zero
        // timeout makes the call return at once.
        let ready = unsafe { libc::poll(&mut pending, 1, 0) };
        assert!(
            ready >= 0,
            "poll failed: {}",
            std::io::Error::last_os_error()
        );
        if ready == 0 {
            return;
        }
        assert!(
            start.elapsed() < PATIENCE,
            "the server did not read the kick"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A driver sets its available index more than the queue size ahead of the next request.
/// No request can be taken from such a queue. The queue loop must not spin on it: its
/// thread stays idle, the server says little, and the next machine is served. Before the
/// fix the loop took nothing, found notifications on, and went on, so the machine's leave
/// could not join the thread and no next machine was served.
#[test]
fn a_wrong_available_index_leaves_the_queue_idle_and_the_next_machine_is_served() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    let stderr = serving.0.stderr.take().unwrap();
    let lines =
        std::thread::spawn(move || BufReader::new(stderr).lines().map_while(Result::ok).count());
    wait_until_serving(&mut serving, &socket);
    {
        let memory = guest_memory(scratch.path());
        let mut machine = Frontend::connect(&socket, 2).unwrap();
        let kick = EventFd::new(EFD_NONBLOCK).unwrap();
        let call = EventFd::new(EFD_NONBLOCK).unwrap();
        start_queue(&mut machine, &memory, GOOD_RINGS, &kick, &call);
        // One more than the queue size ahead of the next request: nothing can be taken.
        memory
            .write_all_at(&(QUEUE_SIZE + 1).to_le_bytes(), AVAIL + 2)
            .unwrap();
        machine.set_vring_enable(QUEUE, true).unwrap();
        kick.write(1).unwrap();
        wait_until_kick_is_read(&kick);
    }
    // The machine has left. The next one is served, and its request is answered.
    drop(assert_serves(&socket));
    let memory = guest_memory(scratch.path());
    put_request(&memory);
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_queue(&mut machine, &memory, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(
            start.elapsed() < PATIENCE,
            "the next machine's request was not answered"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(machine);
    stop(&mut serving);
    let said = lines.join().unwrap();
    assert!(
        said <= 20,
        "the server said {said} lines while a queue held a wrong index"
    );
}

/// A driver's available ring starts in the last bytes of the guest memory: its index is
/// readable, and the entry of the first request is past the end. The library checks only
/// the start of a ring, so it takes this queue as it is. Nothing can be taken from it, and
/// the queue loop must not spin on it: its thread stays idle, the server says little, and
/// the next machine is served. Before the fix the index said that a request was pending, so
/// notifications stayed on and the loop went on, with a message for every try.
#[test]
fn an_available_ring_past_the_end_of_memory_leaves_the_queue_idle_and_the_next_machine_is_served() {
    // The index is the last two bytes of the memory, and the first entry starts after them.
    const AVAIL_PAST_END: u64 = GUEST_MEMORY - 4;
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    let stderr = serving.0.stderr.take().unwrap();
    let lines =
        std::thread::spawn(move || BufReader::new(stderr).lines().map_while(Result::ok).count());
    wait_until_serving(&mut serving, &socket);
    {
        let memory = guest_memory(scratch.path());
        // The driver has offered one request, whose entry cannot be read.
        memory
            .write_all_at(&1u16.to_le_bytes(), AVAIL_PAST_END + 2)
            .unwrap();
        let mut machine = Frontend::connect(&socket, 2).unwrap();
        let rings = Rings {
            avail: AVAIL_PAST_END,
            ..GOOD_RINGS
        };
        let kick = EventFd::new(EFD_NONBLOCK).unwrap();
        let call = EventFd::new(EFD_NONBLOCK).unwrap();
        start_queue(&mut machine, &memory, rings, &kick, &call);
        machine.set_vring_enable(QUEUE, true).unwrap();
        kick.write(1).unwrap();
        wait_until_kick_is_read(&kick);
    }
    // The machine has left. The next one is served, and its request is answered.
    drop(assert_serves(&socket));
    let memory = guest_memory(scratch.path());
    put_request(&memory);
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_queue(&mut machine, &memory, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(
            start.elapsed() < PATIENCE,
            "the next machine's request was not answered"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(machine);
    stop(&mut serving);
    let said = lines.join().unwrap();
    assert!(
        said <= 20,
        "the server said {said} lines while a queue held an available ring past the end of memory"
    );
}

/// A driver's used ring starts inside the guest memory, and its tail does not: its flags
/// and index are the last four bytes of the memory. With event indices on, the server
/// writes the `avail_event` after the ring's entries to answer a kick, and that write is
/// past the end. The queue is kicked with nothing in it. The failure must be logged, and
/// the next machine must be served. Before the fix the queue thread ended with an error,
/// which the library drops without a word: no line was logged, and the queue was dead.
#[test]
fn a_used_ring_past_the_end_of_memory_is_logged_and_the_next_machine_is_served() {
    // The used ring's flags and index are the last four bytes of the memory, and the
    // `avail_event` after its entries is past the end.
    const USED_PAST_END: u64 = GUEST_MEMORY - 4;
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    let lines = log_lines(&mut serving);
    wait_until_serving(&mut serving, &socket);
    {
        let memory = guest_memory(scratch.path());
        let mut machine = Frontend::connect(&socket, 2).unwrap();
        let rings = Rings {
            used: USED_PAST_END,
            ..GOOD_RINGS
        };
        let kick = EventFd::new(EFD_NONBLOCK).unwrap();
        let call = EventFd::new(EFD_NONBLOCK).unwrap();
        start_queue(&mut machine, &memory, rings, &kick, &call);
        machine.set_vring_enable(QUEUE, true).unwrap();
        kick.write(1).unwrap();
        wait_until_kick_is_read(&kick);
    }
    // The failure is logged, and the line names the queue. The server does not end its
    // queue, so the failure is the only line it has to say.
    let failure = format!("could not serve queue {QUEUE}: ");
    if let Err(seen) = wait_for_log(&lines, &failure) {
        panic!("the failure of the used ring was not logged as \"{failure}\": {seen:?}");
    }
    // The machine has left. The next one is served, and its request is answered.
    drop(assert_serves(&socket));
    let memory = guest_memory(scratch.path());
    put_request(&memory);
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_queue(&mut machine, &memory, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(
            start.elapsed() < PATIENCE,
            "the next machine's request was not answered"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(machine);
    stop(&mut serving);
}

/// A queue fails on its kick: its used ring is past the end of the memory, so the server
/// cannot write the `avail_event` that answers the kick. The failure is logged, and the
/// machine goes on over the same connection: as after a reset, it stops the queue, sets it
/// up again with rings the server can write, and puts a request in. The server must answer
/// it. A queue thread that ended with the failure never sees the new kick, and the request
/// stays unanswered.
#[test]
fn a_queue_that_failed_is_served_again_on_the_same_connection() {
    const USED_PAST_END: u64 = GUEST_MEMORY - 4;
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let mut serving = Serving(spawn(&image, &socket));
    let lines = log_lines(&mut serving);
    wait_until_serving(&mut serving, &socket);
    let memory = guest_memory(scratch.path());
    let mut machine = Frontend::connect(&socket, 2).unwrap();
    let rings = Rings {
        used: USED_PAST_END,
        ..GOOD_RINGS
    };
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_queue(&mut machine, &memory, rings, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    kick.write(1).unwrap();
    // The machine sets the queue up again only once the failure is logged: the failure has
    // then been handled, and the next kick is the one that must be served. The line's
    // wording is `used_ring_past_the_end_of_memory_is_logged`'s to check, not this test's.
    if let Err(seen) = wait_for_log(&lines, "could not serve") {
        panic!("the queue did not fail as a used ring past the end should: {seen:?}");
    }
    machine.get_vring_base(QUEUE).unwrap();
    let kick = EventFd::new(EFD_NONBLOCK).unwrap();
    let call = EventFd::new(EFD_NONBLOCK).unwrap();
    start_vring(&mut machine, GOOD_RINGS, &kick, &call);
    machine.set_vring_enable(QUEUE, true).unwrap();
    put_request(&memory);
    kick.write(1).unwrap();
    let start = Instant::now();
    while answered(&memory) == 0 {
        assert!(
            start.elapsed() < PATIENCE,
            "the queue that failed did not answer its request after it was set up again"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(machine);
    stop(&mut serving);
}
