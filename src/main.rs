use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{Args, Parser, Subcommand, ValueEnum};
use flocon::mount::Mount;
use flocon::store::{self, Options, Store};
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
    /// Serve an image to virtual machines, over virtio-fs
    Virtiofs {
        image: PathBuf,
        /// Unix socket for the hypervisor to connect to
        socket: PathBuf,
        /// Request queues, usually one per virtual CPU
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=63))]
        queues: u8,
        #[command(flatten)]
        tuning: Tuning,
    },
    /// Verify that an image is consistent
    Check { image: PathBuf },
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

fn mount(image: &Path, mount_point: &Path, background: bool, tuning: &Tuning) -> AnyResult<()> {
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
    if background {
        foreground.ready();
        leave_terminal();
    }
    let stopping = AtomicBool::new(false);
    let (detacher, stop, image_store) = (mount.clone(), stopping, store.clone());
    std::thread::spawn(move || {
        for _ in signals.forever() {
            if stop.swap(true, Ordering::Relaxed) {
                // Asked twice: programs still use the files, and lose them.
                warn!("stopping without waiting for the programs that use the files");
                std::process::exit(if image_store.close().is_ok() { 0 } else { 1 });
            }
            info!("unmounting");
            if let Err(e) = detacher.detach() {
                error!("could not unmount: {e}");
                stop.store(false, Ordering::Relaxed);
            }
        }
    });
    mount.wait();
    store.close()?;
    info!("unmounted");
    Ok(())
}

/// Serves virtual machines until a signal.
fn virtiofs(image: &Path, socket: &Path, queues: u8, tuning: &Tuning) -> AnyResult<()> {
    // Before the image is opened: the socket path may be the image, reached by another
    // name, and a socket that another process serves is refused without touching the image.
    flocon::virtiofs::check_socket_path(socket)?;
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let store = tuning.open(image)?;
    let served = store.clone();
    let path = socket.to_owned();
    let threads = tuning.threads.into();
    std::thread::spawn(move || {
        if let Err(e) = flocon::virtiofs::serve(served, &path, queues.into(), threads) {
            error!("{e}");
            std::process::exit(1);
        }
    });
    signals.forever().next();
    info!("stopping");
    store.close()?;
    flocon::virtiofs::remove_socket(socket);
    Ok(())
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

fn main() -> ExitCode {
    let cli = Cli::parse();
    let level = match cli.log_level {
        LogLevel::Trace => Level::TRACE,
        LogLevel::Debug => Level::DEBUG,
        LogLevel::Info => Level::INFO,
        LogLevel::Warn => Level::WARN,
        LogLevel::Error => Level::ERROR,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_target(false)
        .with_writer(io::stderr)
        .init();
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
        } => mount(image, mount_point, *daemonize, tuning),
        Command::Virtiofs {
            image,
            socket,
            queues,
            tuning,
        } => virtiofs(image, socket, *queues, tuning),
        Command::Check { image } => check(image),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e}");
            ExitCode::FAILURE
        }
    }
}
