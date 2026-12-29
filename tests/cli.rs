//! The command line, as a person meets it: what is printed when an image cannot
//! be opened, or when a mount cannot be made, and whether the output has colour.
//! How a mount stops is in `tests/full_disk.rs`: it needs `/dev/fuse`.

use std::path::Path;
use std::process::{Command, Output};

/// `flocon mount` on a new image, with `PATH` set to `path`.
fn mount_with_path(dir: &Path, mount_point: &Path, path: &Path) -> Output {
    let image = dir.join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("mount")
        .arg(&image)
        .arg(mount_point)
        .env("PATH", path)
        .output()
        .unwrap()
}

/// A mount that needs `fusermount3` names it when the program is not installed.
/// Root mounts without it, so there is nothing to prove for root.
#[test]
fn a_missing_fusermount_is_named() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root mounts without fusermount3");
        return;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let no_programs = dir.path().join("bin");
    std::fs::create_dir(&no_programs).unwrap();
    let out = mount_with_path(dir.path(), &mount_point, &no_programs);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "mount succeeded: {stderr}");
    assert!(stderr.contains("fusermount3"), "{stderr}");
    assert!(!stderr.contains("descriptor I/O error"), "{stderr}");
}

/// A missing mount point is still reported as itself, not as a missing program.
#[test]
fn a_missing_mount_point_is_not_blamed_on_fusermount() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mount_point = dir.path().join("missing");
    let no_programs = dir.path().join("bin");
    std::fs::create_dir(&no_programs).unwrap();
    let out = mount_with_path(dir.path(), &mount_point, &no_programs);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "mount succeeded: {stderr}");
    assert!(stderr.contains("invalid mountpoint"), "{stderr}");
    assert!(!stderr.contains("fusermount3"), "{stderr}");
}

/// `umount` of a directory that is not mounted is refused, and the directory is named.
#[test]
fn umount_of_a_directory_that_is_not_mounted_is_refused() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("umount")
        .arg(&mount_point)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let named = mount_point.canonicalize().unwrap();
    assert!(!out.status.success(), "umount succeeded: {stderr}");
    assert!(
        stderr.contains("is not mounted") && stderr.contains(named.to_str().unwrap()),
        "{stderr}"
    );
}

/// `umount` refuses a mount that Flocon does not serve, and leaves it alone: `/proc` is a mount
/// of another kind.
#[test]
fn umount_refuses_a_mount_that_is_not_flocon() {
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .args(["umount", "/proc"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "umount succeeded: {stderr}");
    assert!(stderr.contains("is not a mount of Flocon"), "{stderr}");
    assert!(
        std::path::Path::new("/proc/self").exists(),
        "/proc went away"
    );
}

/// `umount` of a missing mount point names it.
#[test]
fn umount_of_a_missing_mount_point_names_it() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing");
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("umount")
        .arg(&missing)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "umount succeeded: {stderr}");
    assert!(
        stderr.contains(missing.to_str().unwrap()) && stderr.contains("No such file"),
        "{stderr}"
    );
}

/// Every command that opens an image names it when the image is missing.
#[test]
fn a_missing_image_is_named() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing.flocon");
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let image = missing.to_str().unwrap();
    let mount_point = mount_point.to_str().unwrap();
    let commands: [&[&str]; 2] = [&["mount", image, mount_point], &["check", image]];
    for args in commands {
        let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains(image) && stderr.contains("No such file"),
            "{args:?}: {stderr}"
        );
    }
}

/// Output that is not a terminal is plain text: a file or a pipe gets no colour codes.
#[test]
fn output_that_is_not_a_terminal_has_no_colour_codes() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let missing = dir.path().join("missing.flocon");
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    // NO_COLOR is removed: it would turn colour off whatever the program does.
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("mount")
        .arg(&missing)
        .arg(&mount_point)
        .env_remove("NO_COLOR")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("No such file"), "{stderr}");
    assert!(
        !stderr.contains('\u{1b}'),
        "colour codes in output that is not a terminal: {stderr:?}"
    );
}

/// Runs `flocon` on a machine with no system log: the sockets of the journal and of syslog
/// are missing.
fn without_system_log(command: &mut Command) -> &mut Command {
    command
        .env("FLOCON_JOURNAL_SOCKET", "/nonexistent/journal")
        .env("FLOCON_SYSLOG_SOCKET", "/nonexistent/syslog")
}

/// `--daemonize` sends its messages to the system log. Where there is none, it refuses to
/// start unless a log file keeps the messages, and it says so before it goes to the background.
#[test]
fn a_daemon_without_a_system_log_or_a_log_file_is_refused() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let image = dir.path().join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    let mount_point = dir.path().join("mnt");
    std::fs::create_dir(&mount_point).unwrap();
    let out = without_system_log(
        Command::new(env!("CARGO_BIN_EXE_flocon"))
            .args(["mount", "--daemonize"])
            .arg(&image)
            .arg(&mount_point),
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the daemon started: {stderr}");
    assert!(
        stderr.contains("no system log") && stderr.contains("--log-file"),
        "{stderr}"
    );
}

/// A log file that cannot be opened stops the start, and the message names the file.
#[test]
fn a_log_file_that_cannot_be_opened_is_refused_by_name() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let log = dir.path().join("missing").join("flocon.log");
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg("--log-file")
        .arg(&log)
        .args(["check", "missing.flocon"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "the command ran: {stderr}");
    assert!(stderr.contains(&log.display().to_string()), "{stderr}");
}

/// A log file that cannot be written does not swallow messages: the failure is said on
/// standard error, and the messages go on there.
#[test]
fn a_log_file_that_cannot_be_written_is_said_on_standard_error() {
    if !std::path::Path::new("/dev/full").exists() {
        eprintln!("skipped: no /dev/full");
        return;
    }
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .args(["--log-file", "/dev/full", "check", "missing.flocon"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot write to the log file /dev/full"),
        "{stderr}"
    );
    assert!(stderr.contains("No such file"), "{stderr}");
}

/// Without a system log, a daemon that is given a log file keeps its messages there, and
/// the start that fails says why in the file as well.
#[test]
fn a_daemon_with_a_log_file_keeps_its_messages_without_a_system_log() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let image = dir.path().join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    let mount_point = dir.path().join("missing");
    let log = dir.path().join("flocon.log");
    let out = without_system_log(
        Command::new(env!("CARGO_BIN_EXE_flocon"))
            .arg("--log-file")
            .arg(&log)
            .args(["mount", "--daemonize"])
            .arg(&image)
            .arg(&mount_point),
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let kept = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(kept.contains("invalid mountpoint"), "the file has: {kept}");
}

/// The next datagram that holds `needle`, from a fake system log. It fails after five seconds
/// without one.
fn datagram_with(socket: &std::os::unix::net::UnixDatagram, needle: &str) -> String {
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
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

/// A daemon that fails to start sends the failure to the system log, when there is one: the
/// syslog socket here, since the journal is absent. The failure is an error (priority 3).
#[test]
fn a_failed_daemon_start_is_sent_to_the_system_log() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let image = dir.path().join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    let syslog_path = dir.path().join("syslog");
    let syslog = std::os::unix::net::UnixDatagram::bind(&syslog_path).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .env("FLOCON_JOURNAL_SOCKET", "/nonexistent/journal")
        .env("FLOCON_SYSLOG_SOCKET", &syslog_path)
        .args(["mount", "--daemonize"])
        .arg(&image)
        .arg(dir.path().join("missing"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let text = datagram_with(&syslog, "invalid mountpoint");
    assert!(
        text.starts_with("<27>flocon["),
        "not an error from flocon: {text}"
    );
}

/// Under systemd, standard error is the journal's own stream: `JOURNAL_STREAM` names it. The
/// messages go to the journal alone, with their priority, and none is written to the stream.
#[test]
fn under_systemd_messages_go_to_the_journal_and_not_to_standard_error() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::{UnixDatagram, UnixStream};
    use std::process::Stdio;

    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let journal_path = dir.path().join("journal");
    let journal = UnixDatagram::bind(&journal_path).unwrap();
    let (mut stream, child_end) = UnixStream::pair().unwrap();
    let stream_id = {
        let meta = std::fs::metadata(format!("/proc/self/fd/{}", child_end.as_raw_fd())).unwrap();
        format!("{}:{}", meta.dev(), meta.ino())
    };
    let status = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .env("FLOCON_JOURNAL_SOCKET", &journal_path)
        .env("FLOCON_SYSLOG_SOCKET", "/nonexistent/syslog")
        .env("JOURNAL_STREAM", stream_id)
        .arg("mount")
        .arg(dir.path().join("missing.flocon"))
        .arg(dir.path().join("mnt"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(OwnedFd::from(child_end)))
        .status()
        .unwrap();
    assert!(!status.success());
    let text = datagram_with(&journal, "cannot open");
    assert!(
        text.starts_with("PRIORITY=3\n"),
        "not an error in the journal: {text}"
    );
    stream.set_nonblocking(true).unwrap();
    let mut written = Vec::new();
    let _ = stream.read_to_end(&mut written);
    assert!(
        written.is_empty(),
        "standard error got: {}",
        String::from_utf8_lossy(&written)
    );
}

/// A mount that cannot start does not tell its service manager that it is ready. A missing mount
/// point fails the start before anything is mounted, and nothing is sent to `NOTIFY_SOCKET`.
#[test]
fn a_mount_that_cannot_start_does_not_say_it_is_ready() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let image = dir.path().join("disk.flocon");
    flocon::store::create(&image, 0o755, 0, 0).unwrap();
    let notify_path = dir.path().join("notify");
    let notify = std::os::unix::net::UnixDatagram::bind(&notify_path).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flocon"))
        .env("NOTIFY_SOCKET", &notify_path)
        .arg("mount")
        .arg(&image)
        .arg(dir.path().join("missing"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "mount succeeded: {stderr}");
    notify.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 1024];
    assert!(
        notify.recv(&mut buf).is_err(),
        "the mount said it was ready although its start failed"
    );
}
