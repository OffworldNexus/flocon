//! Where messages go, and how each one is written there.
//!
//! A message goes to every destination of its process:
//! - standard error, when it is open to a person: a terminal, in colour unless `NO_COLOR`
//!   is set. A daemon leaves its terminal once it is ready, and then does not write there;
//! - the system log, with each message's priority: the journal, or syslog where there is
//!   no journal. A process under systemd writes to the journal alone, because its standard
//!   error is the journal's stream already. A daemon writes to the system log;
//! - the file of `--log-file`, appended to in any mode. It is opened with `O_APPEND`, so a
//!   log that is truncated for rotation keeps receiving messages at its new end.
//!
//! A destination that fails is kept. Its failure is written to the others once, when it
//! starts, and the next messages try it again. A system log that restarted is connected
//! again. A message longer than one datagram is cut into pieces. A daemon with no system log
//! is refused unless it has a log file, so that its messages have a home.
//!
//! A panic is a message too, at error level, and the panic hook writes it to the same
//! destinations: standard error is `/dev/null` in a daemon, so a panic printed there is lost.

use std::env;
use std::fmt::{Debug, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};

/// Where the journal accepts messages, in its native protocol.
const JOURNAL: &str = "/run/systemd/journal/socket";
/// Where syslog accepts messages.
const SYSLOG: &str = "/dev/log";

/// The two system logs.
#[derive(Clone, Copy)]
enum Kind {
    Journal,
    Syslog,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Journal => "the journal",
            Kind::Syslog => "syslog",
        }
    }

    /// The longest piece sent in one datagram. The kernel takes datagrams of about 200 KiB,
    /// but syslog implementations cut long lines, so their pieces are shorter.
    fn piece(self) -> usize {
        match self {
            Kind::Journal => 64 * 1024,
            Kind::Syslog => 8 * 1024,
        }
    }
}

/// A system log: a socket connected to the journal or to syslog. A log that restarted is a
/// new socket at the same path, so the connection to the old one fails, and the next message
/// connects again.
struct System {
    kind: Kind,
    path: PathBuf,
    socket: UnixDatagram,
    failing: bool,
}

impl System {
    fn open(kind: Kind, path: PathBuf) -> io::Result<System> {
        let socket = connect(&path)?;
        Ok(System {
            kind,
            path,
            socket,
            failing: false,
        })
    }

    fn write(&mut self, level: Level, text: &str) -> io::Result<()> {
        for piece in pieces(text, self.kind.piece()) {
            self.send(level, piece)?;
        }
        Ok(())
    }

    /// Sends one piece. A failure may mean that the log restarted: connect again, and try once
    /// more.
    fn send(&mut self, level: Level, piece: &str) -> io::Result<()> {
        match self.transmit(level, piece) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.socket = connect(&self.path)?;
                self.transmit(level, piece)
            }
        }
    }

    fn transmit(&self, level: Level, piece: &str) -> io::Result<()> {
        let datagram = match self.kind {
            Kind::Journal => {
                // The native protocol: `NAME=value` lines, and for a value that is not a single
                // line, its name, then its length as eight bytes, then its bytes.
                let mut datagram = format!(
                    "PRIORITY={}\nSYSLOG_IDENTIFIER=flocon\nMESSAGE\n",
                    journal_priority(level)
                )
                .into_bytes();
                datagram.extend_from_slice(&(piece.len() as u64).to_le_bytes());
                datagram.extend_from_slice(piece.as_bytes());
                datagram.push(b'\n');
                datagram
            }
            Kind::Syslog => {
                // Facility daemon (3), so the priority is 24 plus the severity.
                format!(
                    "<{}>flocon[{}]: {}",
                    24 + journal_priority(level),
                    std::process::id(),
                    piece.replace('\n', " ")
                )
                .into_bytes()
            }
        };
        self.socket.send(&datagram).map(|_| ())
    }
}

/// Cuts `text` into pieces of at most `limit` bytes, each at a character boundary. An empty
/// text is one empty piece.
fn pieces(mut text: &str, limit: usize) -> Vec<&str> {
    let mut out = Vec::new();
    while text.len() > limit {
        let mut cut = limit;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let (head, tail) = text.split_at(cut);
        out.push(head);
        text = tail;
    }
    out.push(text);
    out
}

/// The severity of a message, as syslog and the journal number it.
fn journal_priority(level: Level) -> u8 {
    match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        _ => 7,
    }
}

/// The file of `--log-file`, with its path for the messages about it.
struct LogFile {
    path: PathBuf,
    file: File,
    failing: bool,
}

/// Where this process writes. Set by `configure`, and narrowed by `background`.
struct Targets {
    stderr: bool,
    stderr_failing: bool,
    colour: bool,
    system: Option<System>,
    file: Option<LogFile>,
}

static TARGETS: Mutex<Targets> = Mutex::new(Targets {
    stderr: true,
    stderr_failing: false,
    colour: false,
    system: None,
    file: None,
});

/// Messages from the panic hook that found the lock taken, by the thread that panicked under
/// it. The next message writes them first.
static PENDING: Mutex<Vec<(Level, String)>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn targets() -> MutexGuard<'static, Targets> {
    lock(&TARGETS)
}

/// Records what a write did to one destination. A failure is reported when it starts, and a
/// recovery when it ends; the writes in between are retried silently.
fn health(failing: &mut bool, result: io::Result<()>, what: &str, news: &mut Vec<(Level, String)>) {
    match (result, *failing) {
        (Ok(()), true) => {
            *failing = false;
            news.push((Level::INFO, format!("{what} writes again")));
        }
        (Ok(()), false) => {}
        (Err(e), false) => {
            *failing = true;
            news.push((
                Level::ERROR,
                format!("cannot write to {what}: {e}; its messages are lost until it writes again"),
            ));
        }
        (Err(_), true) => {}
    }
}

impl Targets {
    /// Writes the messages that waited for the lock, then `text`, to every destination.
    fn deliver(&mut self, level: Level, text: &str) {
        let waiting = std::mem::take(&mut *lock(&PENDING));
        for (level, text) in waiting
            .iter()
            .map(|(level, text)| (*level, text.as_str()))
            .chain([(level, text)])
        {
            self.round(level, text);
        }
    }

    /// Writes one message, then tells the destinations about any change of their health, in
    /// messages of their own. The telling is written too, so a destination that changes then
    /// is told as well. The rounds are bounded, so that a destination that flaps cannot keep
    /// them going.
    fn round(&mut self, level: Level, text: &str) {
        let mut news = Vec::new();
        self.write(level, text, &mut news);
        for _ in 0..3 {
            if news.is_empty() {
                return;
            }
            let level = if news.iter().any(|(level, _)| *level == Level::ERROR) {
                Level::ERROR
            } else {
                Level::INFO
            };
            let note = news
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            news = Vec::new();
            self.write(level, &note, &mut news);
        }
    }

    /// One write to each destination. A destination that fails stays one: the next message
    /// tries it again.
    fn write(&mut self, level: Level, text: &str, news: &mut Vec<(Level, String)>) {
        let time = timestamp();
        if self.stderr {
            let line = if self.colour {
                coloured(&time, level, text)
            } else {
                plain(&time, level, text)
            };
            let result = io::stderr().write_all(line.as_bytes());
            health(&mut self.stderr_failing, result, "standard error", news);
        }
        if let Some(file) = &mut self.file {
            let what = format!("the log file {}", file.path.display());
            let result = file.file.write_all(plain(&time, level, text).as_bytes());
            health(&mut file.failing, result, &what, news);
        }
        if let Some(system) = &mut self.system {
            let what = system.kind.name();
            let result = system.write(level, text);
            health(&mut system.failing, result, what, news);
        }
    }
}

fn timestamp() -> String {
    let mut time = String::new();
    let _ = SystemTime.format_time(&mut Writer::new(&mut time));
    time
}

fn plain(time: &str, level: Level, text: &str) -> String {
    format!("{time} {:>5} {text}\n", level.as_str())
}

fn coloured(time: &str, level: Level, text: &str) -> String {
    let code = match level {
        Level::ERROR => 31,
        Level::WARN => 33,
        Level::INFO => 32,
        Level::DEBUG => 34,
        Level::TRACE => 35,
    };
    format!(
        "\x1b[2m{time}\x1b[0m \x1b[{code}m{:>5}\x1b[0m {text}\n",
        level.as_str()
    )
}

/// The message of an event: its `message`, and its other fields after it.
#[derive(Default)]
struct Text(String);

impl Visit for Text {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        // A record from the `log` crate has `log.file` and `log.module_path`: the paths of the
        // machine that built the library. They mean nothing to the person who reads the message.
        if field.name().starts_with("log.") {
            return;
        }
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

/// The subscriber: every event goes to the destinations of this process.
struct Sink {
    max: Level,
}

impl Subscriber for Sink {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.max
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        // Flocon opens no spans; the id only has to be valid.
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut text = Text::default();
        event.record(&mut text);
        targets().deliver(*event.metadata().level(), &text.0);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// The panic hook. It replaces the default one, which prints to standard error alone.
pub fn report_panic(info: &PanicHookInfo<'_>) {
    let thread = std::thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let location = info
        .location()
        .map(|l| format!(" at {l}"))
        .unwrap_or_default();
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic without a message".into());
    write_from_hook(
        Level::ERROR,
        &format!("thread '{name}' panicked{location}: {message}"),
    );
}

/// How long the panic hook waits for a thread that logs at that moment to let go of the lock.
/// It is as long as `lock_socket` waits for a lock: a holder that keeps the lock longer is not
/// writing a message.
const HOOK_WAIT: Duration = Duration::from_secs(2);

/// Writes a message from the panic hook. Another thread that logs holds the lock for a moment,
/// so the hook waits for it, and writes the message itself: a release build aborts right after
/// the hook, and a message left for a later one would be lost. The wait is bounded, because the
/// hook may run on the thread that holds the lock (a panic under it), where waiting would
/// deadlock. Then the message waits in `PENDING` for the next message, and is lost if the
/// process aborts first.
fn write_from_hook(level: Level, text: &str) {
    let deadline = Instant::now() + HOOK_WAIT;
    loop {
        match TARGETS.try_lock() {
            Ok(mut targets) => return targets.deliver(level, text),
            Err(TryLockError::Poisoned(e)) => return e.into_inner().deliver(level, text),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => break,
        }
    }
    lock(&PENDING).push((level, text.to_owned()));
}

/// Installs the subscriber for this process, at `level` and more severe, and the panic hook.
/// Until `configure`, messages go to standard error.
pub fn install(level: Level) -> Result<(), String> {
    tracing::subscriber::set_global_default(Sink { max: level }).map_err(|e| e.to_string())?;
    // Libraries log through `log` (fuse-backend-rs does). Those records are forwarded to
    // the subscriber, so that none is lost.
    tracing_log::LogTracer::init().map_err(|e| e.to_string())?;
    std::panic::set_hook(Box::new(report_panic));
    Ok(())
}

/// Opens the log file for appending. Failing to open it stops the start.
fn open_log(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))
}

/// A socket path for messages: the default, or the one a test gives in `variable`.
fn socket_path(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable).map_or_else(|| PathBuf::from(default), PathBuf::from)
}

/// Connects to a socket that takes messages.
fn connect(path: &Path) -> io::Result<UnixDatagram> {
    let socket = UnixDatagram::unbound()?;
    socket.connect(path)?;
    Ok(socket)
}

fn journal() -> Option<System> {
    System::open(Kind::Journal, socket_path("FLOCON_JOURNAL_SOCKET", JOURNAL)).ok()
}

fn syslog() -> Option<System> {
    System::open(Kind::Syslog, socket_path("FLOCON_SYSLOG_SOCKET", SYSLOG)).ok()
}

/// The system log: the journal where there is one, else syslog.
fn system_log() -> Option<System> {
    journal().or_else(syslog)
}

/// Whether standard error is the journal's stream, which systemd names in `JOURNAL_STREAM`
/// as `device:inode` of the socket.
fn under_systemd() -> bool {
    let Some(stream) = env::var_os("JOURNAL_STREAM") else {
        return false;
    };
    let Ok(meta) = std::fs::metadata("/proc/self/fd/2") else {
        return false;
    };
    format!("{}:{}", meta.dev(), meta.ino()).as_bytes() == stream.as_encoded_bytes()
}

/// Chooses the destinations of this process, before it does anything else. `daemon` says
/// whether it goes to the background, and `log_file` is the `--log-file` option.
pub fn configure(daemon: bool, log_file: Option<&Path>) -> Result<(), String> {
    let file = match log_file {
        Some(path) => Some(LogFile {
            path: path.to_owned(),
            file: open_log(path)?,
            failing: false,
        }),
        None => None,
    };
    let (stderr, system) = if daemon {
        let system = system_log();
        if system.is_none() && file.is_none() {
            return Err(
                "no system log is reachable: neither the journal nor syslog accepts messages. \
                 Give --log-file PATH, so that the messages are kept there"
                    .into(),
            );
        }
        // Standard error stays open until the daemon is ready: a start that fails is said there.
        (true, system)
    } else if let (true, Some(journal)) = (under_systemd(), journal()) {
        (false, Some(journal))
    } else {
        (true, None)
    };
    let mut targets = targets();
    targets.stderr = stderr;
    targets.stderr_failing = false;
    targets.colour =
        io::stderr().is_terminal() && env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    targets.system = system;
    targets.file = file;
    Ok(())
}

/// Stops writing to standard error. A daemon calls it once it is ready and has left its
/// terminal, which is `/dev/null` from then on.
pub fn background() {
    targets().stderr = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// The destinations are the process's own, so the tests that set them run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets the destinations for one test, without colour.
    fn use_destinations(stderr: bool, file: Option<&Path>, system: Option<System>) {
        let mut targets = targets();
        targets.stderr = stderr;
        targets.colour = false;
        targets.system = system;
        targets.file = file.map(|p| LogFile {
            path: p.to_owned(),
            file: open_log(p).unwrap(),
            failing: false,
        });
    }

    fn syslog_at(path: &Path) -> System {
        System::open(Kind::Syslog, path.to_owned()).unwrap()
    }

    /// Collects what a fake system log receives, in a thread. The channel closes after one
    /// second without a datagram.
    fn collect(socket: UnixDatagram) -> mpsc::Receiver<Vec<u8>> {
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 256 * 1024];
            while let Ok(n) = socket.recv(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        rx
    }

    fn text(datagram: &[u8]) -> String {
        String::from_utf8_lossy(datagram).into_owned()
    }

    /// A message from a library that uses the `log` crate reaches the destinations with its
    /// text, and without the `log.*` fields, which carry the build machine's paths.
    #[test]
    fn a_record_from_the_log_crate_keeps_its_text_and_not_the_build_paths() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flocon.log");
        use_destinations(false, Some(&file), None);
        tracing::subscriber::with_default(Sink { max: Level::TRACE }, || {
            tracing_log::log::Log::log(
                &tracing_log::LogTracer::new(),
                &tracing_log::log::Record::builder()
                    .args(format_args!("a library says so"))
                    .level(tracing_log::log::Level::Warn)
                    .target("fuse_backend_rs::session")
                    .module_path_static(Some("fuse_backend_rs::session"))
                    .file_static(Some("/build/machine/registry/session.rs"))
                    .line(Some(12))
                    .build(),
            );
        });
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("a library says so"), "{written}");
        assert!(
            !written.contains("log.") && !written.contains("/build/machine"),
            "{written}"
        );
    }

    /// A syslog that restarts is a new socket at the same path. The connection to the old one
    /// fails, and the next message still reaches the new one.
    #[test]
    fn a_restarted_syslog_gets_the_next_message_on_its_new_socket() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("syslog");
        let first = UnixDatagram::bind(&path).unwrap();
        use_destinations(false, None, Some(syslog_at(&path)));
        targets().deliver(Level::INFO, "started");
        let mut buf = [0u8; 4096];
        first.recv(&mut buf).unwrap();
        drop(first);
        std::fs::remove_file(&path).unwrap();
        let second = collect(UnixDatagram::bind(&path).unwrap());
        targets().deliver(Level::INFO, "stopped cleanly");
        let got: Vec<String> = second.iter().map(|d| text(&d)).collect();
        assert!(got.iter().any(|t| t.contains("stopped cleanly")), "{got:?}");
    }

    /// A message longer than one datagram is cut into pieces that each fit, and the message
    /// after it still arrives: the system log is not given up because of its length.
    #[test]
    fn a_message_too_long_for_one_datagram_is_split_and_the_next_one_arrives() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("syslog");
        let received = collect(UnixDatagram::bind(&path).unwrap());
        use_destinations(false, None, Some(syslog_at(&path)));
        targets().deliver(Level::DEBUG, &"x".repeat(300_000));
        targets().deliver(Level::INFO, "after the long one");
        let got: Vec<String> = received.iter().map(|d| text(&d)).collect();
        let xs: usize = got.iter().map(|t| t.matches('x').count()).sum();
        assert_eq!(xs, 300_000, "the long message did not arrive whole");
        assert!(
            got.iter().any(|t| t.contains("after the long one")),
            "{got:?}"
        );
    }

    /// A log file that cannot be written is said once on the other destinations, and it stays
    /// a destination: the next messages try it again.
    #[test]
    fn a_failing_log_file_is_reported_once_and_kept() {
        if !Path::new("/dev/full").exists() {
            eprintln!("skipped: no /dev/full");
            return;
        }
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("syslog");
        let received = collect(UnixDatagram::bind(&path).unwrap());
        use_destinations(false, Some(Path::new("/dev/full")), Some(syslog_at(&path)));
        for message in ["one", "two", "three"] {
            targets().deliver(Level::INFO, message);
        }
        let got: Vec<String> = received.iter().map(|d| text(&d)).collect();
        let notes = got
            .iter()
            .filter(|t| t.contains("cannot write to the log file"))
            .count();
        assert_eq!(notes, 1, "{got:?}");
        assert!(got.iter().any(|t| t.contains("three")), "{got:?}");
        assert!(targets().file.is_some(), "the failing log file was dropped");
    }

    /// Runs `body` on a thread that panics, with this module's panic hook, and returns whether
    /// it panicked. A deadlock fails the test after ten seconds.
    fn panic_in_thread(body: impl FnOnce() + Send + 'static) -> bool {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(report_panic));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let panicked = std::thread::spawn(body).join().is_err();
            let _ = tx.send(panicked);
        });
        let outcome = rx.recv_timeout(Duration::from_secs(10));
        std::panic::set_hook(previous);
        outcome.expect("the panic deadlocked the logging lock")
    }

    /// A panic goes to the destinations of the process, as an error. Standard error is
    /// `/dev/null` in a daemon, so a panic that is only printed there is lost.
    #[test]
    fn a_panic_is_written_to_the_log_file() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flocon.log");
        use_destinations(false, Some(&file), None);
        assert!(panic_in_thread(|| panic!("plain panic")));
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("plain panic"), "{written}");
        assert!(written.contains("ERROR"), "{written}");
    }

    /// A panic while the logging lock is held does not wait for that lock. The message is
    /// written with the next one, so it is not lost.
    ///
    /// The panic runs in a child process of this test binary. A deadlock leaves the lock taken
    /// for ever, and in this process that would stop every other test that writes a message;
    /// the watchdog kills the child instead, so the test fails.
    #[test]
    fn a_panic_under_the_logging_lock_is_kept_for_the_next_message() {
        if let Some(file) = env::var_os("FLOCON_PANIC_UNDER_LOCK") {
            // The child: it panics under the lock, then writes the next message.
            use_destinations(false, Some(Path::new(&file)), None);
            assert!(panic_in_thread(|| {
                let _held = targets();
                panic!("panic under the lock");
            }));
            targets().deliver(Level::INFO, "next message");
            return;
        }
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flocon.log");
        let mut child = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::a_panic_under_the_logging_lock_is_kept_for_the_next_message",
                "--test-threads=1",
            ])
            .env("FLOCON_PANIC_UNDER_LOCK", &file)
            .spawn()
            .unwrap();
        let (finished, watch) = mpsc::channel::<()>();
        let pid = child.id();
        std::thread::spawn(move || {
            if watch.recv_timeout(Duration::from_secs(10)).is_err() {
                // SAFETY: the child is ours and has not been waited for yet, so its pid is still
                // its own.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        });
        let status = child.wait().unwrap();
        let _ = finished.send(());
        assert!(
            status.success(),
            "the panic under the lock did not come back: {status}"
        );
        let written = std::fs::read_to_string(&file).unwrap();
        let panic_at = written
            .find("panic under the lock")
            .unwrap_or_else(|| panic!("the panic is lost: {written}"));
        assert!(
            panic_at < written.find("next message").unwrap(),
            "{written}"
        );
    }

    /// `install` sets the panic hook, so that a panic in any thread reaches the destinations. It
    /// runs in a child process, as the subscriber can be installed once per process.
    #[test]
    fn install_makes_a_panic_reach_the_log_file() {
        if let Some(file) = env::var_os("FLOCON_INSTALL_CHILD") {
            install(Level::INFO).unwrap();
            configure(false, Some(Path::new(&file))).unwrap();
            let _ = std::thread::spawn(|| panic!("panic after install")).join();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flocon.log");
        let status = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::install_makes_a_panic_reach_the_log_file",
                "--test-threads=1",
            ])
            .env("FLOCON_INSTALL_CHILD", &file)
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(written.contains("panic after install"), "{written}");
    }

    /// A panic while another thread logs waits for that thread to let go of the lock, and is
    /// written then, without a later message: a release build aborts right after the hook.
    #[test]
    fn a_panic_while_another_thread_logs_is_written_without_a_later_message() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("flocon.log");
        use_destinations(false, Some(&file), None);
        let (held, taken) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _held = targets();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        });
        taken.recv().unwrap();
        assert!(panic_in_thread(|| panic!(
            "panic while another thread logs"
        )));
        holder.join().unwrap();
        let written = std::fs::read_to_string(&file).unwrap();
        assert!(
            written.contains("panic while another thread logs"),
            "the panic waited for a later message: {written}"
        );
    }
}
