//! Serves an image to virtual machines, as a virtio-fs device over vhost-user.
//!
//! The device has a queue for urgent requests and one or more for the others.
//! Each has a thread that takes requests from the guest. It executes one itself,
//! as nothing is faster than that, and leaves the rest to a pool, so that a slow
//! `fsync` does not delay the reads behind it.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::{Reader, VirtioFsReaderExt, VirtioFsWriter};
use tracing::{info, warn};
use vhost::vhost_user::Listener;
use vhost::vhost_user::message::{VhostUserProtocolFeatures, VhostUserVirtioFeatures};
use vhost_user_backend::{
    VhostUserBackend, VhostUserDaemon, VringMutex, VringStateGuard, VringStateMutGuard, VringT,
};
use virtio_queue::{DescriptorChain, Error as VirtQueError, QueueOwnedT, QueueT};
use vm_memory::{Bytes, GuestAddress, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{
    EventConsumer, EventFlag, EventNotifier, new_event_consumer_and_notifier,
};

use crate::fuse::Fuse;
use crate::store::Store;

const VIRTIO_F_VERSION_1: u32 = 32;
const VIRTIO_RING_F_INDIRECT_DESC: u32 = 28;
const VIRTIO_RING_F_EVENT_IDX: u32 = 29;
const QUEUE_SIZE: usize = 1024;
/// Request queues, beside the urgent one. The device offers all of them, and the
/// machine's QEMU sets how many it uses. The most is 63: each queue has a bit in the
/// `u64` mask of `queues_per_thread`, so the urgent queue and these make 64 bits.
const REQUEST_QUEUES: usize = 63;

/// Requests that wait for the disk.
const FUSE_FSYNC: u32 = 20;
const FUSE_FSYNCDIR: u32 = 30;
const FUSE_SYNCFS: u32 = 50;

type Memory = Arc<GuestMemoryMmap>;
type Mem = GuestMemoryAtomic<GuestMemoryMmap>;
type Vring = Queue;

/// A queue, as the library drives it. The library tells the device nothing when a
/// queue starts again or stops, so the device wraps the vring and sees those moments
/// here. The requests taken from the queue are counted until they are answered.
#[derive(Clone)]
struct Queue {
    ring: VringMutex,
    flight: Arc<Flight>,
}

/// The requests taken from a queue and not answered yet.
#[derive(Default)]
struct Flight {
    taken: Mutex<usize>,
    answered: Condvar,
}

/// A request taken and not answered yet. Dropping it says that it is answered.
struct Taken(Arc<Flight>);

impl Drop for Taken {
    fn drop(&mut self) {
        let mut taken = self.0.taken.lock().unwrap_or_else(|e| e.into_inner());
        *taken -= 1;
        self.0.answered.notify_all();
    }
}

impl Queue {
    /// Takes the next request, counted as taken. The count rises under the lock of
    /// the queue, which a stop takes to stop it: no request is taken once it is stopped.
    fn take(&self, mem: Memory) -> Option<(DescriptorChain<Memory>, Taken)> {
        let mut ring = self.ring.get_mut();
        let chain = ring.get_queue_mut().pop_descriptor_chain(mem)?;
        *self.flight.taken.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Some((chain, Taken(self.flight.clone())))
    }

    /// Makes the queue thread look at the queue again. It polls the kick of the queue,
    /// and the guest sends no kick for the requests that came while the queue was
    /// stopped: a write to the kick is the device's own.
    fn wake(&self) {
        let state = self.ring.get_ref();
        let Some(kick) = state.get_kick().as_ref() else {
            return;
        };
        let one = 1u64;
        // SAFETY: the kick is an open eventfd of this queue, and `one` lives across the
        // call. An eventfd takes an 8-byte counter.
        let written = unsafe {
            libc::write(
                kick.as_raw_fd(),
                std::ptr::from_ref(&one).cast(),
                std::mem::size_of::<u64>(),
            )
        };
        if written < 0 {
            warn!("could not wake a queue: {}", io::Error::last_os_error());
        }
    }

    /// Waits until every request taken from the queue is answered. Their answers are
    /// written into the queue's memory, so a stop must not return before them.
    fn wait_answered(&self) {
        let mut taken = self.flight.taken.lock().unwrap_or_else(|e| e.into_inner());
        while *taken > 0 {
            taken = self
                .flight
                .answered
                .wait(taken)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl<'a> VringStateGuard<'a, Mem> for Queue {
    type G = <VringMutex as VringStateGuard<'a, Mem>>::G;
}

impl<'a> VringStateMutGuard<'a, Mem> for Queue {
    type G = <VringMutex as VringStateMutGuard<'a, Mem>>::G;
}

impl VringT<Mem> for Queue {
    fn new(mem: Mem, max_queue_size: u16) -> Result<Self, VirtQueError> {
        Ok(Queue {
            ring: VringMutex::new(mem, max_queue_size)?,
            flight: Arc::default(),
        })
    }

    fn get_ref(&self) -> <Self as VringStateGuard<'_, Mem>>::G {
        self.ring.get_ref()
    }

    fn get_mut(&self) -> <Self as VringStateMutGuard<'_, Mem>>::G {
        self.ring.get_mut()
    }

    fn add_used(&self, desc_index: u16, len: u32) -> Result<(), VirtQueError> {
        self.ring.add_used(desc_index, len)
    }

    fn signal_used_queue(&self) -> io::Result<()> {
        self.ring.signal_used_queue()
    }

    fn enable_notification(&self) -> Result<bool, VirtQueError> {
        self.ring.enable_notification()
    }

    fn disable_notification(&self) -> Result<(), VirtQueError> {
        self.ring.disable_notification()
    }

    fn needs_notification(&self) -> Result<bool, VirtQueError> {
        self.ring.needs_notification()
    }

    fn set_enabled(&self, enabled: bool) {
        self.ring.set_enabled(enabled)
    }

    fn set_queue_info(
        &self,
        desc_table: u64,
        avail_ring: u64,
        used_ring: u64,
    ) -> Result<(), VirtQueError> {
        self.ring.set_queue_info(desc_table, avail_ring, used_ring)
    }

    fn queue_next_avail(&self) -> u16 {
        self.ring.queue_next_avail()
    }

    fn set_queue_next_avail(&self, base: u16) {
        self.ring.set_queue_next_avail(base)
    }

    fn set_queue_next_used(&self, idx: u16) {
        self.ring.set_queue_next_used(idx)
    }

    fn queue_used_idx(&self) -> Result<u16, VirtQueError> {
        self.ring.queue_used_idx()
    }

    fn set_queue_size(&self, num: u16) {
        self.ring.set_queue_size(num)
    }

    fn set_queue_event_idx(&self, enabled: bool) {
        self.ring.set_queue_event_idx(enabled)
    }

    fn set_queue_ready(&self, ready: bool) {
        self.ring.set_queue_ready(ready);
        if ready {
            // A queue that starts again may hold requests that came while it was
            // stopped. The guest does not kick for them, so the queue thread is woken.
            self.wake();
        } else {
            // A request taken before the stop is still running, and its answer goes
            // into this queue's memory. The stop returns once it is written.
            self.wait_answered();
        }
    }

    fn set_kick(&self, file: Option<File>) {
        self.ring.set_kick(file)
    }

    fn read_kick(&self) -> io::Result<bool> {
        self.ring.read_kick()
    }

    fn set_call(&self, file: Option<File>) {
        let given = file.is_some();
        self.ring.set_call(file);
        // A request answered before its call was given was answered without an
        // interrupt. The guest learns of it now: an interrupt it does not need costs
        // little, and a lost one stalls the guest.
        if given && let Err(e) = self.ring.signal_used_queue() {
            warn!("could not notify the guest: {e}");
        }
    }

    fn set_err(&self, file: Option<File>) {
        self.ring.set_err(file)
    }
}

/// A request, and where to answer it.
struct Job {
    chain: DescriptorChain<Memory>,
    vring: Vring,
    /// Held until the answer is written: the queue's stop waits for it.
    _taken: Taken,
}

impl Job {
    fn is_slow(&self) -> bool {
        // The header is `len: u32, opcode: u32, ...`.
        let Some(first) = self.chain.clone().next() else {
            return false;
        };
        let opcode = first.addr().0.checked_add(4).map(vm_memory::GuestAddress);
        let opcode = opcode.and_then(|a| self.chain.memory().read_obj::<u32>(a).ok());
        matches!(
            opcode.map(u32::from_le),
            Some(FUSE_FSYNC | FUSE_FSYNCDIR | FUSE_SYNCFS)
        )
    }

    fn run(self, server: &Server<Fuse>, event_idx: bool) {
        let head = self.chain.head_index();
        // A malformed request is the guest's problem, but only for that request:
        // the buffers go back to it, and the queue goes on.
        let written = self.answer(server).unwrap_or_else(|e| {
            warn!("ignored a malformed request: {e}");
            0
        });
        let mut ring = self.vring.get_mut();
        if let Err(e) = ring.add_used(head, written) {
            warn!("could not answer a request: {e}");
            return;
        }
        let notify = !event_idx || ring.needs_notification().unwrap_or(true);
        if notify && let Err(e) = ring.signal_used_queue() {
            warn!("could not notify the guest: {e}");
        }
    }

    fn answer(&self, server: &Server<Fuse>) -> Result<u32, String> {
        let mem = self.chain.memory();
        let reader =
            <Reader<'_> as VirtioFsReaderExt<'_>>::from_descriptor_chain(mem, self.chain.clone())
                .map_err(|e| e.to_string())?;
        let writer = VirtioFsWriter::new(mem, self.chain.clone()).map_err(|e| e.to_string())?;
        let written = server
            .handle_message(reader, writer, None, None)
            .map_err(|e| e.to_string())?;
        Ok(written as u32)
    }
}

/// Threads shared by all the queues. They stop when it is dropped.
struct Pool(Sender<Job>);

impl Pool {
    fn new(threads: usize, device: &Arc<Shared>) -> io::Result<Pool> {
        let (sender, receiver) = channel();
        let receiver = Arc::new(Mutex::new(receiver));
        for i in 0..threads {
            let (device, receiver) = (device.clone(), receiver.clone());
            std::thread::Builder::new()
                .name(format!("flocon-{i}"))
                .spawn(move || {
                    while let Some(job) = next_job(&receiver) {
                        job.run(&device.server, device.event_idx.load(Ordering::Relaxed));
                    }
                })?;
        }
        Ok(Pool(sender))
    }
}

fn next_job(jobs: &Mutex<Receiver<Job>>) -> Option<Job> {
    jobs.lock().ok()?.recv().ok()
}

struct Shared {
    server: Server<Fuse>,
    event_idx: AtomicBool,
}

/// The exit events of one daemon, one for each queue thread. A thread stops when its
/// event is signalled, which the daemon does when it ends.
///
/// The library takes the consumer of each event with `into_raw_fd` and registers the
/// number in the thread's epoll. It never closes that number (vhost-user-backend
/// 0.22.0, `event_loop.rs`, `VringEpollHandler::new`), so `Drop` closes it. Each
/// machine gets a daemon of its own, so without that the server would keep one
/// descriptor per queue thread for every machine it has served.
///
/// Why closing is safe: the device is referenced by every queue thread (through its
/// backend), so `Drop` runs only when no thread is left, and no epoll that holds a
/// number is waited on. The number was taken from a consumer the library consumed
/// without closing it, so nothing else owns it. `Cargo.toml` pins the version: a
/// version that closes the number itself would make this a double close.
struct ExitEvents {
    /// Not handed out yet, by thread. What is left here is closed by its own `Drop`.
    pending: Mutex<Vec<Option<(EventConsumer, EventNotifier)>>>,
    /// The numbers of the consumers handed out.
    handed: Mutex<Vec<RawFd>>,
}

impl ExitEvents {
    /// Made before the daemon starts, so that a failure is an error of the server and
    /// not a thread that never stops.
    fn new(threads: usize) -> io::Result<ExitEvents> {
        let pending = (0..threads)
            .map(|_| new_event_consumer_and_notifier(EventFlag::NONBLOCK).map(Some))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(ExitEvents {
            pending: Mutex::new(pending),
            handed: Mutex::new(Vec::new()),
        })
    }

    fn take(&self, thread: usize) -> Option<(EventConsumer, EventNotifier)> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let pair = pending.get_mut(thread)?.take()?;
        self.handed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(pair.0.as_raw_fd());
        Some(pair)
    }
}

impl Drop for ExitEvents {
    fn drop(&mut self) {
        let handed = self.handed.get_mut().unwrap_or_else(|e| e.into_inner());
        for fd in handed.drain(..) {
            // SAFETY: `fd` is a consumer that was handed to the library, which registered
            // it and never closed it: see `ExitEvents`. It is closed here, once.
            unsafe { libc::close(fd) };
        }
    }
}

struct Device {
    shared: Arc<Shared>,
    pool: Pool,
    memory: RwLock<GuestMemoryAtomic<GuestMemoryMmap>>,
    exits: ExitEvents,
}

impl Device {
    /// The memory of the guest, as the queue threads read it.
    fn memory(&self) -> io::Result<Memory> {
        match self.memory.read() {
            Ok(m) => Ok(m.memory().into_inner()),
            Err(_) => Err(io::Error::other("the memory of the guest is lost")),
        }
    }

    /// Handles everything the queue holds.
    fn drain(&self, vring: &Vring) -> io::Result<()> {
        let mem = self.memory()?;
        let event_idx = self.shared.event_idx.load(Ordering::Relaxed);
        loop {
            let mut mine: Option<Job> = None;
            loop {
                let Some((chain, taken)) = vring.take(mem.clone()) else {
                    break;
                };
                let job = Job {
                    chain,
                    vring: vring.clone(),
                    _taken: taken,
                };
                if mine.is_none() && !job.is_slow() {
                    mine = Some(job);
                } else if self.pool.0.send(job).is_err() {
                    return Err(io::Error::other("no thread left"));
                }
            }
            match mine {
                Some(job) => job.run(&self.shared.server, event_idx),
                None => return Ok(()),
            }
        }
    }
}

impl VhostUserBackend for Device {
    type Bitmap = ();
    type Vring = Vring;

    fn num_queues(&self) -> usize {
        1 + REQUEST_QUEUES
    }

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE
    }

    fn features(&self) -> u64 {
        1 << VIRTIO_F_VERSION_1
            | 1 << VIRTIO_RING_F_INDIRECT_DESC
            | 1 << VIRTIO_RING_F_EVENT_IDX
            | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::MQ | VhostUserProtocolFeatures::REPLY_ACK
    }

    fn set_event_idx(&self, enabled: bool) {
        self.shared.event_idx.store(enabled, Ordering::Relaxed);
    }

    fn update_memory(&self, mem: GuestMemoryAtomic<GuestMemoryMmap>) -> io::Result<()> {
        *self.memory.write().unwrap_or_else(|e| e.into_inner()) = mem;
        Ok(())
    }

    fn queues_per_thread(&self) -> Vec<u64> {
        (0..self.num_queues()).map(|i| 1 << i).collect()
    }

    fn exit_event(&self, thread: usize) -> Option<(EventConsumer, EventNotifier)> {
        self.exits.take(thread)
    }

    /// Handles the kick of this thread's queue. A failure is logged here and not returned:
    /// the library ends a queue thread that returns an error, and drops that error without
    /// a word (its drop of `VhostUserHandler` logs only a panic). The queue would then be
    /// dead for as long as the machine stays, with nothing in the log. Kept, the thread
    /// serves the next kick, and a failure is logged each time it happens.
    fn handle_event(
        &self,
        _: u16,
        events: EventSet,
        vrings: &[Vring],
        thread: usize,
    ) -> io::Result<()> {
        // `queues_per_thread` gives thread `i` the queue `i` alone, so the thread's number is
        // the queue's number in the device. The first argument is the queue's place among
        // the thread's queues, which is always 0 here, and it does not name the queue.
        if let Err(e) = self.serve_queue(events, vrings) {
            warn!("could not serve queue {thread}: {e}");
        }
        Ok(())
    }
}

impl Device {
    /// The queue loop of a kick. See `handle_event`, which logs what it returns.
    fn serve_queue(&self, events: EventSet, vrings: &[Vring]) -> io::Result<()> {
        if !events.contains(EventSet::IN) {
            return Ok(());
        }
        let Some(vring) = vrings.first() else {
            return Ok(());
        };
        if !self.shared.event_idx.load(Ordering::Relaxed) {
            return self.drain(vring);
        }
        // Notifications are off while the queue is being emptied. Something may
        // arrive just before they are on again, hence the loop. A stopped queue takes
        // nothing, so it never empties: the loop must leave it, and not enable
        // notifications, which write into the queue's memory. After a reset that memory
        // is another boot's. The check of `ready` and the enabling are one step under the
        // lock of the queue, which a stop (`GET_VRING_BASE`) takes too.
        let mem = self.memory()?;
        loop {
            vring.disable_notification().map_err(io::Error::other)?;
            self.drain(vring)?;
            let more = {
                let mut ring = vring.get_mut();
                if !ring.get_queue().ready() {
                    return Ok(());
                }
                let more = ring.enable_notification().map_err(io::Error::other)?;
                // `enable_notification` says that requests are pending whenever the driver's
                // index differs from the next request, even when that index is more than the
                // queue size ahead. Nothing can be taken then, and the loop would spin on it
                // (see `AvailIter::new`). Such a queue is left alone: notifications are on, so
                // the driver's next kick wakes the thread.
                let queue = ring.get_queue_mut();
                let more = more && queue.iter(mem.clone()).is_ok();
                more && next_entry_is_readable(queue, &mem)
            };
            if !more {
                return Ok(());
            }
        }
    }
}

/// Says whether the entry of the next request can be read from the available ring. The
/// library reads the ring's index to count the requests, and an entry only when it takes
/// one. A ring whose entries run past the end of the guest memory has a readable index and
/// no readable entry: nothing can be taken, yet `enable_notification` still says that a
/// request is pending, so the queue loop would spin on it. The library checks only where a
/// ring starts, so the entry is checked here.
fn next_entry_is_readable(queue: &virtio_queue::Queue, mem: &Memory) -> bool {
    // The available ring is its flags and its index, then one entry of two bytes per slot.
    const ENTRIES_AT: u64 = 4;
    const ENTRY_SIZE: u64 = 2;
    let Some(slot) = queue.next_avail().checked_rem(queue.size()) else {
        return false;
    };
    let Some(addr) = queue
        .avail_ring()
        .checked_add(ENTRIES_AT + ENTRY_SIZE * u64::from(slot))
    else {
        return false;
    };
    mem.read_obj::<u16>(GuestAddress(addr)).is_ok()
}

/// Says whether the socket path may be bound. Returns true when a stale socket is
/// there, which a previous run left behind and which may be replaced. Anything
/// else is refused with an error, and is left as it is.
///
/// The check does not follow links, and refuses a link even when it points at a
/// socket: the link itself is not a socket, and removing it would delete a file
/// that is not one. The decision is made on the file at the path, not on its name:
/// the image may be reached by a hard link or a symlink, and both are refused.
///
/// A socket that a process listens on is refused too: replacing it would take the
/// machines of a running server away from it. See `listened_to`.
pub fn check_socket_path(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} exists and is not a socket, so it is not replaced",
                    path.display()
                ),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    if listened_to(path)? {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "another process listens on {}, so it is not replaced",
                path.display()
            ),
        ));
    }
    Ok(true)
}

/// Says whether a process listens on the socket. Nothing listens on a stale
/// socket, so a connect to it is refused. A connect that gets through is taken by
/// the server as a machine that leaves at once: it reads the end of the connection
/// and goes back to waiting, and no machine is disturbed. A waiting server takes
/// the connect at its next accept; a serving one takes it after the machine
/// leaves. A connect that would wait, because the server's queue is full, fails
/// with `WouldBlock`: a busy server is a live one. Any other error is taken as a
/// live socket too, and refused.
fn listened_to(path: &Path) -> io::Result<bool> {
    match connect_now(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(false),
        Err(e) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "cannot tell whether {} is in use, so it is not replaced: {e}",
                path.display()
            ),
        )),
    }
}

/// Connects without waiting. `UnixStream::connect` waits while the listener's queue
/// of pending connections is full, and a busy server may never empty it: a probe
/// would hang the command. Here a full queue is `WouldBlock`.
fn connect_now(path: &Path) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: a zeroed `sockaddr_un` is valid: it holds only integers and arrays of them.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is too long for a socket path", path.display()),
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    // SAFETY: socket takes no pointers. A negative result is an error, checked below.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a new descriptor, and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: fd is an open socket, and addr is a sockaddr_un of `len` bytes that lives
    // across the call. The kernel reads it and keeps no pointer to it.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), std::ptr::from_ref(&addr).cast(), len) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(fd))
}

/// A socket path that this process bound, and the file it made there.
pub struct BoundSocket {
    path: PathBuf,
    /// The device and inode of the socket: what the path must still hold to be removed.
    file: (u64, u64),
}

impl BoundSocket {
    /// Removes the socket on exit, but only if the path still holds the socket this
    /// process made. Another server may have bound the path since, and its socket is
    /// not this one's to remove. The removal is under the lock of the path, as the bind
    /// is. If the lock cannot be taken in time, the socket is left in place with a
    /// warning: the next run replaces it, and the exit does not wait for ever. It does
    /// not probe: this server's listener is still open, and a probe would take this
    /// server for a machine.
    pub fn remove(&self) {
        let _lock = match lock_socket(&self.path) {
            Ok(lock) => lock,
            Err(e) => {
                warn!("{} is left in place: {e}", self.path.display());
                return;
            }
        };
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == self.file
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Binds the socket path for one server. A stale socket is replaced, and anything
/// else is refused, as `check_socket_path` says.
///
/// The check, the removal and the bind are one step under the lock of the socket
/// path (see `lock_socket`). Two servers started on one path at the same instant both
/// find a stale socket; without the lock, the one that removes it second would remove
/// the socket the first has just bound. With it, the second finds the first's socket
/// live, and is refused. The directory of the socket must still be private to its
/// owner, as /run/user/$UID is, so that nothing else replaces the socket in between.
pub fn bind(path: &Path) -> io::Result<(BoundSocket, UnixListener)> {
    let _lock = lock_socket(path)?;
    if check_socket_path(path)? {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    let bound = BoundSocket {
        path: path.to_owned(),
        file: (meta.dev(), meta.ino()),
    };
    Ok((bound, listener))
}

/// How long a server waits for the lock of a socket path. The lock is held for one
/// check and bind, or one removal, which take milliseconds. A holder that keeps it
/// longer is not a server of this program, and the answer is a refusal: a server must
/// not stall, and a signal must still stop it.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Takes the lock of a socket path, and holds it until the file is dropped. The lock is
/// a file beside the socket, `<socket>.lock`: created with mode 0600, opened without
/// following a link, and never removed, so that its name always means the same file.
/// Only a process that may open that file can take the lock, and a process that can
/// only read the directory cannot stall a server. The lock is advisory: it orders the
/// servers of this program, which is all it is for.
fn lock_socket(socket: &Path) -> io::Result<File> {
    let mut name = socket.as_os_str().to_owned();
    name.push(".lock");
    let lock = PathBuf::from(name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&lock)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "{} is not a regular file, so the lock of {} is not taken",
                lock.display(),
                socket.display()
            ),
        ));
    }
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        // SAFETY: flock takes a descriptor and no pointers, and `file` is open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "{} is held by another process, so {} is not used",
                        lock.display(),
                        socket.display()
                    ),
                ));
            }
            _ => return Err(e),
        }
    }
}

/// Binds `socket` and serves it: see `serve_on`.
pub fn serve(store: Arc<Store>, socket: &Path, threads: usize) -> io::Result<()> {
    let (_, listener) = bind(socket)?;
    serve_on(store, listener, threads)
}

/// Serves one virtual machine after another, for ever, on a listener that `bind`
/// made. A machine that restarts with a new process connects again. It returns `Ok`
/// once its store has been closed by its owner, and an error only when the image
/// fails.
pub fn serve_on(store: Arc<Store>, listener: UnixListener, threads: usize) -> io::Result<()> {
    serve_on_ready(store, listener, threads, || {})
}

/// `serve_on`, which calls `ready` once the first device is set up and about to accept machines.
/// A failure before that is a failed start, and `ready` is not called for it.
pub fn serve_on_ready(
    store: Arc<Store>,
    listener: UnixListener,
    threads: usize,
    ready: impl FnOnce(),
) -> io::Result<()> {
    let mut ready = Some(ready);
    // Not `Listener::new`: that listener removes its path when it is dropped, and
    // the server returns an error at any time. By then the path may hold a file that
    // is not a socket, or another server's socket. A socket left by such an exit is
    // replaced by the next run, and `BoundSocket::remove` is the only removal.
    let shown = listener
        .local_addr()?
        .as_pathname()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut listener = Listener::from(listener);
    loop {
        let shared = Arc::new(Shared {
            server: Server::new(Fuse(store.clone())),
            event_idx: AtomicBool::new(false),
        });
        let memory = GuestMemoryAtomic::new(GuestMemoryMmap::new());
        let device = Device {
            pool: Pool::new(threads, &shared)?,
            shared,
            memory: RwLock::new(memory.clone()),
            exits: ExitEvents::new(1 + REQUEST_QUEUES)?,
        };
        let mut daemon = VhostUserDaemon::new("flocon".into(), Arc::new(device), memory)
            .map_err(|e| other(&e))?;
        info!("waiting for a virtual machine on {shown}");
        if let Some(ready) = ready.take() {
            ready();
        }
        daemon.start(&mut listener).map_err(|e| other(&e))?;
        info!("a virtual machine is connected");
        match daemon.wait() {
            Ok(()) => info!("the virtual machine left"),
            Err(e) => info!("the virtual machine left: {}", other(&e)),
        }
        store.release_all();
        let synced = store.sync();
        // Its owner began to close the store while the machine was connected. That
        // `close` may still be running: it commits and flushes what was acknowledged,
        // and reports its own failures, real ones included. A sync that fails now is
        // that close refusing, so there is nothing to serve. Otherwise a failed sync
        // is a failure of the image, and it ends the server.
        if store.is_closing() {
            return Ok(());
        }
        synced?;
    }
}

fn other(e: &vhost_user_backend::Error) -> io::Error {
    io::Error::other(format!("{e}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, RwLock, mpsc};
    use std::time::{Duration, Instant};

    use fuse_backend_rs::api::server::Server;
    use vhost_user_backend::{VhostUserBackend, VringT};
    use vm_memory::{Bytes, GuestAddress, GuestAddressSpace, GuestMemoryAtomic, GuestMemoryMmap};
    use vmm_sys_util::epoll::EventSet;

    use crate::fuse::Fuse;
    use crate::store::{New, Options, ROOT, Store, create};

    use super::{Device, ExitEvents, FUSE_FSYNC, Mem, Pool, REQUEST_QUEUES, Shared, Vring, serve};

    const SIZE: u16 = 16;
    const DESC: u64 = 0x0;
    const AVAIL: u64 = 0x1000;
    const USED: u64 = 0x2000;
    const BUFFER: u64 = 0x3000;
    const MEMORY: u64 = 0x4000;
    /// Descriptor flags: the chain goes on at `next`, and the buffer is written by the device.
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;

    /// A device over a new image, and its queue as a machine leaves it: ready, with
    /// `EVENT_IDX` on, and nothing in it yet.
    fn device(dir: &std::path::Path) -> (Device, Vring, Mem, Arc<Store>) {
        let image = dir.join("image");
        create(&image, 0o755, 0, 0).unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        let memory = GuestMemoryAtomic::new(
            GuestMemoryMmap::from_ranges(&[(GuestAddress(0), MEMORY as usize)]).unwrap(),
        );
        let shared = Arc::new(Shared {
            server: Server::new(Fuse(store.clone())),
            event_idx: AtomicBool::new(false),
        });
        let device = Device {
            pool: Pool::new(1, &shared).unwrap(),
            shared,
            memory: RwLock::new(memory.clone()),
            exits: ExitEvents::new(1 + REQUEST_QUEUES).unwrap(),
        };
        device.set_event_idx(true);
        let vring: Vring = VringT::new(memory.clone(), SIZE).unwrap();
        vring.set_queue_size(SIZE);
        vring.set_queue_info(DESC, AVAIL, USED).unwrap();
        vring.set_queue_next_avail(0);
        vring.set_queue_event_idx(true);
        vring.set_queue_ready(true);
        {
            let guest = memory.memory();
            // The `avail_event` after the used ring's entries: a loop that writes into it
            // would change this marker, where zeroed memory would not show the write.
            guest
                .write_obj(0xABCDu16, GuestAddress(USED + 4 + 8 * SIZE as u64))
                .unwrap();
        }
        (device, vring, memory, store)
    }

    /// Puts one request in the queue, as the guest does: the descriptors of its chain as
    /// `(address, length, flags)`, and the head in the available ring.
    fn put_chain(memory: &Mem, chain: &[(u64, u32, u16)]) {
        let guest = memory.memory();
        for (i, &(addr, len, flags)) in chain.iter().enumerate() {
            let at = DESC + 16 * i as u64;
            let (flags, next) = if i + 1 < chain.len() {
                (flags | NEXT, i as u16 + 1)
            } else {
                (flags, 0)
            };
            guest.write_obj(addr, GuestAddress(at)).unwrap();
            guest.write_obj(len, GuestAddress(at + 8)).unwrap();
            guest.write_obj(flags, GuestAddress(at + 12)).unwrap();
            guest.write_obj(next, GuestAddress(at + 14)).unwrap();
        }
        guest.write_obj(1u16, GuestAddress(AVAIL + 2)).unwrap();
    }

    /// The index of the used ring: how many requests were answered.
    fn used_idx(memory: &Mem) -> u16 {
        memory
            .memory()
            .read_obj::<u16>(GuestAddress(USED + 2))
            .unwrap()
    }

    fn guest_bytes(memory: &Mem) -> Vec<u8> {
        let mut bytes = vec![0u8; MEMORY as usize];
        memory
            .memory()
            .read_slice(&mut bytes, GuestAddress(0))
            .unwrap();
        bytes
    }

    /// A machine stops its queue while a request is in it, and nothing takes the request.
    /// The queue loop must return. It used to spin: a stopped queue takes nothing, so the
    /// loop went on, and each turn wrote into the queue's memory (the `avail_event` of the
    /// used ring, which after a reset is the new boot's memory). A thread that spins there
    /// hangs the daemon's join when the machine leaves, and no next machine is served.
    #[test]
    fn a_stopped_queue_with_requests_not_taken_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (device, vring, memory, _store) = device(dir.path());
        // A request the queue has in it, and nothing has taken.
        put_chain(&memory, &[(BUFFER, 16, 0)]);
        vring.set_queue_ready(false);
        let before = guest_bytes(&memory);
        let device = Arc::new(device);
        let (worker, queue) = (device.clone(), vring.clone());
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(worker.handle_event(0, EventSet::IN, &[queue], 0));
        });
        let result = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the queue loop did not return: it spins on a queue that is stopped");
        result.expect("the queue loop failed");
        assert!(
            guest_bytes(&memory) == before,
            "a stopped queue's memory was written"
        );
    }

    /// A request that is slow: an fsync, which the queue gives to its pool, and whose
    /// flush the test holds. The machine stops its queue meanwhile. The stop must wait
    /// for the answer, which is written into the queue's memory, and not return before it.
    #[test]
    fn a_stop_waits_for_a_request_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let (device, vring, memory, store) = device(dir.path());
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let inode = store.create(ROOT, b"f", &new).unwrap().ino;
        let (entered_tx, entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        store.fail_next_flush(move || {
            entered_tx.send(()).unwrap();
            gate.recv().unwrap();
        });
        // The request: a `fuse_in_header` of 40 bytes, then `fuse_fsync_in`. Its reply
        // goes to the writable buffer at the second descriptor.
        let mut request = [0u8; 56];
        request[0..4].copy_from_slice(&56u32.to_le_bytes());
        request[4..8].copy_from_slice(&FUSE_FSYNC.to_le_bytes());
        request[8..16].copy_from_slice(&1u64.to_le_bytes());
        request[16..24].copy_from_slice(&inode.to_le_bytes());
        memory
            .memory()
            .write_slice(&request, GuestAddress(BUFFER))
            .unwrap();
        put_chain(&memory, &[(BUFFER, 56, 0), (BUFFER + 0x100, 1024, WRITE)]);
        let device = Arc::new(device);
        let (worker, queue) = (device.clone(), vring.clone());
        std::thread::spawn(move || {
            let _ = worker.handle_event(0, EventSet::IN, &[queue], 0);
        });
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the fsync did not reach its flush");
        let (stopped_tx, stopped) = mpsc::channel();
        let queue = vring.clone();
        std::thread::spawn(move || {
            queue.set_queue_ready(false);
            let _ = stopped_tx.send(());
        });
        assert!(
            stopped.recv_timeout(Duration::from_millis(300)).is_err(),
            "the stop returned while the request was still running"
        );
        release.send(()).unwrap();
        stopped
            .recv_timeout(Duration::from_secs(10))
            .expect("the stop did not return once the request was answered");
        assert_eq!(
            used_idx(&memory),
            1,
            "the stop returned before the request was answered"
        );
    }

    /// A machine leaves, and the sync that follows fails while the store is still
    /// open. Nothing has closed the store, so nothing says the image is consistent:
    /// the server must end with that error, and not go on serving as if the failed
    /// sync had not happened.
    #[test]
    fn a_failed_sync_after_a_machine_leaves_ends_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        create(&image, 0o755, 0, 0).unwrap();
        let socket = dir.path().join("flocon.sock");
        let store = Store::open(&image, Options::default()).unwrap();
        // A change, so that the sync has a flush to make: and the flush fails.
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        store.fail_next_flush(|| {});
        let served = store.clone();
        let path = socket.clone();
        let (done, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(serve(served, &path, 1));
        });
        let start = Instant::now();
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&socket) {
                break stream;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "serve did not listen"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(stream);
        let result = exited
            .recv_timeout(Duration::from_secs(20))
            .expect("serve did not return after the machine left");
        let err = result.expect_err("serve ended cleanly although its sync failed");
        assert_eq!(err.raw_os_error(), Some(libc::EIO), "{err}");
        assert!(!store.is_closing(), "the store was not closing");
    }
}
