//! `flocon virtiofs` never deletes a file that is not a socket, whatever path it
//! is given. Run through the command line, as an operator runs it.

use std::fs;
use std::os::unix::fs::{FileTypeExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use flocon::store::{Options, Store};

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

/// A `flocon virtiofs` that is waiting for a virtual machine. Killed when dropped.
struct Serving(Child);

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(image: &Path, socket: &Path) -> Child {
    let _forking = forking();
    Command::new(FLOCON)
        .arg("virtiofs")
        .arg(image)
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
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
        let refused = self.status.is_some_and(|s| !s.success());
        assert!(
            refused,
            "flocon virtiofs did not refuse {}: it kept serving",
            self.socket.display()
        );
        assert!(
            self.stderr.contains("not a socket"),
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

fn stop(serving: &mut Serving) {
    unsafe { libc::kill(serving.0.id() as libc::pid_t, libc::SIGTERM) };
    let status = serving.0.wait().unwrap();
    assert!(
        status.success(),
        "flocon virtiofs did not stop cleanly: {status}"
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
    stop(&mut serving);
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

/// `serve` leaves with an error when the store has closed while a machine is
/// connected. That exit must not delete a file that was given to the socket path
/// in the meantime: the listener must not remove the path when it is dropped.
#[test]
fn an_error_exit_keeps_a_file_that_replaced_the_socket() {
    let scratch = scratch();
    let image = image_in(scratch.path());
    let socket = scratch.path().join("flocon.sock");
    let store = Store::open(&image, Options::default()).unwrap();
    let served = store.clone();
    let path = socket.clone();
    let (done, exited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(flocon::virtiofs::serve(served, &path, 1, 1));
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
    assert!(result.is_err(), "serve kept serving a closed store");
    assert_contents(&socket, b"keep me");
}
