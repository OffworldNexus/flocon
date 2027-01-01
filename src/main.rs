mod logging;
mod notify;

use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use clap::{Args, Parser, Subcommand, ValueEnum};
use flocon::mount::Mount;
use flocon::store::{self, Options, Store};
use flocon::unmount;
use notify::Notify;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tracing::{Level, error, info, warn};

/// A filesystem in a single SQLite file
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// How much to say
    #[arg(long, value_enum, default_value_t = LogLevel::Info, global = true)]
    log_level: LogLevel,

    /// Also append the messages to this file. Truncating it rotates it: it is opened for appending
    #[arg(long, global = true, value_name = "PATH")]
    log_file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Create an image
    Mkfs {
        image: PathBuf,
        /// Permissions of the root directory, in octal
        #[arg(long, value_parser = parse_octal, default_value = "755")]
        mode: u32,
        /// Owner of the root directory
        #[arg(long, default_value_t = 0)]
        uid: u32,
        /// Group of the root directory
        #[arg(long, default_value_t = 0)]
        gid: u32,
    },
    /// Mount an image on this machine
    Mount {
        image: PathBuf,
        mount_point: PathBuf,
        /// Return once the filesystem is mounted, and serve it in the background
        #[arg(long)]
        daemonize: bool,
        #[command(flatten)]
        tuning: Tuning,
    },
    /// Unmount a mount of Flocon, and wait until its image is complete and alone
    ///
    /// Returns 0 once no log is left beside the image and no process holds it: only then
    /// is the image safe to copy. Otherwise it fails and says why, and names the log to keep.
    Umount { mount_point: PathBuf },
    /// Serve an image to virtual machines, over virtio-fs
    Virtiofs {
        image: PathBuf,
        /// Unix socket for the hypervisor to connect to
        socket: PathBuf,
        #[command(flatten)]
        tuning: Tuning,
    },
    /// Verify that an image is consistent
    Check { image: PathBuf },
    /// Upgrade an image to the current format, in one transaction. Images older than format 5 cannot be upgraded
    Upgrade { image: PathBuf },
}

#[derive(Args)]
struct Tuning {
    /// Memory for the pages of the image, in MiB
    #[arg(long, default_value_t = Options::default().cache_mib)]
    cache: usize,
    /// Threads that serve requests, and connections that read the image
    ///
    /// With `mount`, this many threads serve requests, one request each. With
    /// `virtiofs`, they form a pool shared by the queues. Each queue thread also runs
    /// requests itself, so more requests than this can run at once. This is also the
    /// number of connections that read the image, besides the one that writes.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=64))]
    threads: u8,
}

impl Tuning {
    fn open(&self, image: &Path) -> store::Result<Arc<Store>> {
        Store::open(
            image,
            Options {
                cache_mib: self.cache,
                readers: self.threads.into(),
            },
        )
    }
}

#[derive(ValueEnum, Clone, Copy)]
enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

fn parse_octal(s: &str) -> Result<u32, String> {
    match u32::from_str_radix(s, 8) {
        Ok(mode) if mode <= 0o7777 => Ok(mode),
        _ => Err("expected permissions in octal, such as 755".into()),
    }
}

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

/// A stop that failed. Its outcome line is logged already, so `main` adds nothing.
#[derive(Debug)]
struct StopFailed;

impl fmt::Display for StopFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the stop failed")
    }
}

impl std::error::Error for StopFailed {}

/// How a stop ends, once. Its two ends can race: the main thread, when the filesystem is
/// unmounted or the server ends, and a signal that asks for a stop without waiting, which
/// closes the image at once. The first to finish closes the image and logs the one
/// outcome line; the other waits for that answer and logs nothing.
#[derive(Default)]
struct Ending(OnceLock<bool>);

impl Ending {
    /// Returns whether the stop was clean. `close` runs once. A failure is logged as
    /// `stop failed` with its reason, then `leaves`, which says what the failure keeps.
    /// A clean stop is `info`; a failed one is `error`: someone must look at it.
    fn finish<E: fmt::Display>(
        &self,
        close: impl FnOnce() -> Result<(), E>,
        leaves: impl FnOnce() -> String,
    ) -> bool {
        *self.0.get_or_init(|| match close() {
            Ok(()) => {
                info!("stopped cleanly");
                true
            }
            Err(e) => {
                error!("stop failed: {e}; {}", leaves());
                false
            }
        })
    }
}

/// The result of a stop that finished, for `main`. A failed stop has logged its outcome.
fn stopped(clean: bool) -> AnyResult<()> {
    if clean {
        Ok(())
    } else {
        Err(Box::new(StopFailed))
    }
}

/// What a failed stop leaves behind: the `-wal` of the image, which holds the changes
/// that were not folded into it. The socket, if any, is named too.
fn kept(store: &Store, socket: Option<&Path>) -> String {
    let log = store.log_path().display().to_string();
    match socket {
        Some(socket) => format!(
            "the log is kept at {log}; {} is left in place",
            socket.display()
        ),
        None => format!("the log is kept at {log}"),
    }
}

/// Tells the process that waits in the foreground how the start went.
struct Foreground(Option<std::fs::File>);

impl Foreground {
    /// Lets the parent exit: the files are there.
    fn ready(&mut self) {
        if let Some(mut pipe) = self.0.take() {
            let _ = pipe.write_all(b"1");
        }
    }
}

/// Continues in a child process. The parent exits when the child is ready, with
/// an error if it died before. Must be called before any thread is started.
fn daemonize() -> io::Result<Foreground> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut read, write) = unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            unsafe { libc::setsid() };
            Ok(Foreground(Some(write)))
        }
        _ => {
            drop(write);
            let ready = read.read(&mut [0]).is_ok_and(|n| n == 1);
            std::process::exit(if ready { 0 } else { 1 });
        }
    }
}

/// Lets go of the terminal, once there is nothing left to say on it.
fn leave_terminal() {
    if let Ok(null) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        use std::os::fd::AsRawFd;
        for fd in 0..3 {
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
}

fn mount(
    image: &Path,
    mount_point: &Path,
    background: bool,
    tuning: &Tuning,
    notify: &Notify,
) -> AnyResult<()> {
    // Relative paths would otherwise be lost if the directory changes. Named, so
    // that a missing image is not reported as a bare `os error`.
    let image = image
        .canonicalize()
        .map_err(|e| format!("cannot open {}: {e}", image.display()))?;
    let mut foreground = if background {
        daemonize()?
    } else {
        Foreground(None)
    };
    // Registered before the mount: a signal in between must not kill the process.
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let store = tuning.open(&image)?;
    let mount = Arc::new(Mount::new(
        store.clone(),
        &image,
        mount_point,
        tuning.threads.into(),
    )?);
    info!("mounted {} on {}", image.display(), mount_point.display());
    notify.ready();
    if background {
        foreground.ready();
        leave_terminal();
        logging::background();
    }
    let stopping = AtomicBool::new(false);
    let (detacher, stop, image_store) = (mount.clone(), stopping, store.clone());
    let shown = mount_point.to_owned();
    let ending = Arc::new(Ending::default());
    let ended = ending.clone();
    std::thread::spawn(move || {
        for _ in signals.forever() {
            if stop.swap(true, Ordering::Relaxed) {
                // Asked twice: programs still use the files, and lose them. When the main
                // thread is closing the image already, this waits for its outcome.
                let clean = ended.finish(
                    || {
                        warn!("stopping without waiting for the programs that use the files");
                        image_store.close()
                    },
                    || kept(&image_store, None),
                );
                std::process::exit(if clean { 0 } else { 1 });
            }
            info!("unmounting");
            if let Err(e) = detacher.detach() {
                // Not an outcome: the process goes on, and a later stop logs its own.
                error!(
                    "could not unmount {}: {e}; it stays mounted, and the next signal tries again",
                    shown.display()
                );
                stop.store(false, Ordering::Relaxed);
            }
        }
    });
    mount.wait();
    let clean = ending.finish(|| store.close(), || kept(&store, None));
    stopped(clean)
}

/// Serves virtual machines until a signal.
fn virtiofs(image: &Path, socket: &Path, tuning: &Tuning, notify: Notify) -> AnyResult<()> {
    // Before the image is opened: the socket path may be the image, reached by another
    // name, and a socket that another process serves is refused without touching the image.
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let (bound, listener) = flocon::virtiofs::bind(socket)?;
    let store = match tuning.open(image) {
        Ok(store) => store,
        Err(e) => {
            bound.remove();
            return Err(e.into());
        }
    };
    let served = store.clone();
    let threads = tuning.threads.into();
    let ending = Arc::new(Ending::default());
    let ended = ending.clone();
    let (watch, shown) = (store.clone(), socket.to_owned());
    std::thread::spawn(move || {
        // Told by the server once its device is set up and it accepts machines: a failure
        // before that is a failed start, which is not announced.
        let ready = move || notify.ready();
        if let Err(e) = flocon::virtiofs::serve_on_ready(served, listener, threads, ready) {
            // The server ends on its own, and nothing removes the socket.
            let clean = ended.finish(|| Err(e), || kept(&watch, Some(&shown)));
            std::process::exit(if clean { 0 } else { 1 });
        }
    });
    signals.forever().next();
    info!("stopping");
    // A socket is removed only by a stop that closed the image: after a failed close it
    // stays, as docs/reference.md says.
    let clean = ending.finish(
        || {
            let closed = store.close();
            if closed.is_ok() {
                bound.remove();
            }
            closed
        },
        || kept(&store, Some(socket)),
    );
    stopped(clean)
}

fn check(image: &Path) -> AnyResult<()> {
    let problems = store::check::check(image)?;
    for problem in &problems {
        println!("{problem}");
    }
    match problems.len() {
        0 => Ok(()),
        n => Err(format!("{n} problems in {}", image.display()).into()),
    }
}

/// Changes the format of an image that is older than the current one, and of format
/// 5 or later. Mounting it refuses the image until then, so that it never changes
/// under someone who still uses an older version.
fn upgrade(image: &Path) -> AnyResult<()> {
    let upgrade = store::upgrade(image, store::STEPS)?;
    if upgrade.from == upgrade.to {
        info!("{} is already in format {}", image.display(), upgrade.to);
    } else {
        info!(
            "upgraded {} from format {} to format {}",
            image.display(),
            upgrade.from,
            upgrade.to
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    // SAFETY: first thing in `main`: the process has one thread, see `Notify::take`.
    let notify = unsafe { Notify::take() };
    let cli = Cli::parse();
    let level = match cli.log_level {
        LogLevel::Trace => Level::TRACE,
        LogLevel::Debug => Level::DEBUG,
        LogLevel::Info => Level::INFO,
        LogLevel::Warn => Level::WARN,
        LogLevel::Error => Level::ERROR,
    };
    if let Err(e) = logging::install(level) {
        eprintln!("flocon: cannot log: {e}");
        return ExitCode::FAILURE;
    }
    let daemon = matches!(
        cli.command,
        Command::Mount {
            daemonize: true,
            ..
        }
    );
    if let Err(e) = logging::configure(daemon, cli.log_file.as_deref()) {
        error!("{e}");
        return ExitCode::FAILURE;
    }
    let result = match &cli.command {
        Command::Mkfs {
            image,
            mode,
            uid,
            gid,
        } => store::create(image, *mode, *uid, *gid).map_err(Into::into),
        Command::Mount {
            image,
            mount_point,
            daemonize,
            tuning,
        } => mount(image, mount_point, *daemonize, tuning, &notify),
        Command::Umount { mount_point } => unmount::unmount(mount_point).map_err(Into::into),
        Command::Virtiofs {
            image,
            socket,
            tuning,
        } => virtiofs(image, socket, tuning, notify),
        Command::Check { image } => check(image),
        Command::Upgrade { image } => upgrade(image),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // A failed stop has logged its one line already.
            if !e.is::<StopFailed>() {
                error!("{e}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use super::Ending;

    /// Two ends of one stop call `finish` together. The close runs once, and both get its
    /// answer: the second end never closes the store itself.
    fn two_callers(close: fn() -> Result<(), io::Error>) -> (usize, Vec<bool>) {
        let ending = Arc::new(Ending::default());
        let closes = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (ending, closes, barrier) = (ending.clone(), closes.clone(), barrier.clone());
                thread::spawn(move || {
                    barrier.wait();
                    ending.finish(
                        || {
                            closes.fetch_add(1, Ordering::SeqCst);
                            // Long enough for the other caller to arrive while this close runs.
                            thread::sleep(Duration::from_millis(50));
                            close()
                        },
                        || "the log is kept at /x-wal".into(),
                    )
                })
            })
            .collect();
        let answers = callers.into_iter().map(|c| c.join().unwrap()).collect();
        (closes.load(Ordering::SeqCst), answers)
    }

    #[test]
    fn two_ends_of_a_stop_close_once_and_agree_that_it_was_clean() {
        let (closes, answers) = two_callers(|| Ok(()));
        assert_eq!(closes, 1, "the store was closed {closes} times");
        assert_eq!(answers, [true, true]);
    }

    #[test]
    fn two_ends_of_a_stop_close_once_and_agree_that_it_failed() {
        let (closes, answers) = two_callers(|| Err(io::Error::other("a reader still uses it")));
        assert_eq!(closes, 1, "the store was closed {closes} times");
        assert_eq!(answers, [false, false]);
    }
}
