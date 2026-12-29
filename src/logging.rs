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
//! A destination that fails is dropped, and its failure is written to the others. A daemon
//! with no system log is refused unless it has a log file, so that its messages have a home.

use std::env;
use std::fmt::{Debug, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};

/// Where the journal accepts messages, in its native protocol.
const JOURNAL: &str = "/run/systemd/journal/socket";
/// Where syslog accepts messages.
const SYSLOG: &str = "/dev/log";

/// A socket that takes messages for the system log, connected to it.
enum System {
    Journal(UnixDatagram),
    Syslog(UnixDatagram),
}

impl System {
    fn send(&self, level: Level, text: &str) -> io::Result<()> {
        match self {
            System::Journal(socket) => {
                // The native protocol: `NAME=value` lines, and for a value that is not a single
                // line, its name, then its length as eight bytes, then its bytes.
                let mut datagram = format!(
                    "PRIORITY={}\nSYSLOG_IDENTIFIER=flocon\nMESSAGE\n",
                    journal_priority(level)
                )
                .into_bytes();
                datagram.extend_from_slice(&(text.len() as u64).to_le_bytes());
                datagram.extend_from_slice(text.as_bytes());
                datagram.push(b'\n');
                socket.send(&datagram).map(|_| ())
            }
            System::Syslog(socket) => {
                // Facility daemon (3), so the priority is 24 plus the severity.
                let line = format!(
                    "<{}>flocon[{}]: {}",
                    24 + journal_priority(level),
                    std::process::id(),
                    text.replace('\n', " ")
                );
                socket.send(line.as_bytes()).map(|_| ())
            }
        }
    }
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

/// Where this process writes. Set by `configure`, and narrowed by `background`.
struct Targets {
    stderr: bool,
    colour: bool,
    system: Option<System>,
    file: Option<(PathBuf, File)>,
}

static TARGETS: Mutex<Targets> = Mutex::new(Targets {
    stderr: true,
    colour: false,
    system: None,
    file: None,
});

fn targets() -> MutexGuard<'static, Targets> {
    TARGETS.lock().unwrap_or_else(|e| e.into_inner())
}

impl Targets {
    /// Writes one message to every destination. A destination that fails is dropped, and
    /// the failure is written to the ones that are left.
    fn deliver(&mut self, level: Level, text: &str) {
        let time = timestamp();
        let mut lost = Vec::new();
        if self.stderr {
            let line = if self.colour {
                coloured(&time, level, text)
            } else {
                plain(&time, level, text)
            };
            if let Err(e) = io::stderr().write_all(line.as_bytes()) {
                self.stderr = false;
                lost.push(format!("standard error: {e}"));
            }
        }
        if let Some((path, mut file)) = self.file.take() {
            match file.write_all(plain(&time, level, text).as_bytes()) {
                Ok(()) => self.file = Some((path, file)),
                Err(e) => lost.push(format!("the log file {}: {e}", path.display())),
            }
        }
        if let Some(system) = self.system.take() {
            match system.send(level, text) {
                Ok(()) => self.system = Some(system),
                Err(e) => lost.push(format!("the system log: {e}")),
            }
        }
        for what in lost {
            self.deliver(
                Level::ERROR,
                &format!("cannot write to {what}; its messages are not written from now on"),
            );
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

/// Installs the subscriber for this process, at `level` and more severe. Until `configure`,
/// messages go to standard error.
pub fn install(level: Level) -> Result<(), String> {
    tracing::subscriber::set_global_default(Sink { max: level }).map_err(|e| e.to_string())?;
    // Libraries log through `log` (fuse-backend-rs does). Those records are forwarded to
    // the subscriber, so that none is lost.
    tracing_log::LogTracer::init().map_err(|e| e.to_string())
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

/// Connects to a socket that takes messages, if one listens there.
fn connect(path: &Path) -> Option<UnixDatagram> {
    let socket = UnixDatagram::unbound().ok()?;
    socket.connect(path).ok()?;
    Some(socket)
}

fn journal() -> Option<System> {
    connect(&socket_path("FLOCON_JOURNAL_SOCKET", JOURNAL)).map(System::Journal)
}

/// The system log: the journal where there is one, else syslog.
fn system_log() -> Option<System> {
    journal().or_else(|| connect(&socket_path("FLOCON_SYSLOG_SOCKET", SYSLOG)).map(System::Syslog))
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
        Some(path) => Some((path.to_owned(), open_log(path)?)),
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
