//! Merges SQLite's writes to the write-ahead log.
//!
//! SQLite appends each page to the log with two writes: the page, then the 24
//! bytes of its header, which come before it in the file. Apart from the cost of
//! the system calls, these are never aligned. Each append touches the last block
//! of the previous one, which the kernel may be busy sending to the disk, and
//! must then wait for. On a loaded disk, large writes were ten times slower than
//! they should be.
//!
//! This is a "VFS" as SQLite calls them. It passes everything on to the normal
//! one, except that pages appended to the log gather in a buffer.
//!
//! What must hold is that a page is in the file before anyone looks for it:
//! - other connections look once the transaction is committed. The header of the
//!   last page of a transaction says so, and empties the buffer;
//! - the connection itself, or an fsync, goes through this file, and empties the
//!   buffer first;
//! - writes that are not appends, with which SQLite corrects pages it has already
//!   written, are not buffered.

use std::ffi::{CStr, c_int, c_void};
#[cfg(test)]
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;

use rusqlite::ffi::{
    SQLITE_IOERR_WRITE, SQLITE_OK, SQLITE_OPEN_WAL, sqlite3_file, sqlite3_int64,
    sqlite3_io_methods, sqlite3_vfs, sqlite3_vfs_find, sqlite3_vfs_register,
};

pub const NAME: &CStr = c"flocon";
const CAPACITY: usize = 1 << 20;
/// The normal VFS cannot write 128 KiB or more at once.
const MAX_WRITE: usize = 64 << 10;
/// Size of what comes before each page in the log. Bytes 4 to 8 are zero except
/// for the last page of a transaction.
const PAGE_HEADER: usize = 24;
/// Size of the header of the log, which SQLite writes when it starts it over.
const LOG_HEADER: i64 = 32;

/// The start of a log file, as SQLite sees it. The file of the normal VFS is
/// right after, in the same allocation, which SQLite makes.
#[repr(C)]
struct Log {
    methods: *const sqlite3_io_methods,
    buffer: Vec<u8>,
    /// Where the buffer goes in the file.
    start: i64,
    /// Where the next page will be appended, header included, if we know.
    tail: Option<i64>,
    /// The last write was a page. This is where its header goes, and where the
    /// page ends.
    page: Option<(i64, i64)>,
    /// The name SQLite opened the file under: the test seam of the image's sync
    /// finds the image by it.
    #[cfg(test)]
    name: std::path::PathBuf,
}

/// Test seam: the next `fsync` of the image at this path fails with `EIO`, once
/// `hook` has run inside it. The hook stands for the disk: it leaves the image as
/// the disk held it before the writes that the failed sync was to make durable.
#[cfg(test)]
pub(crate) type ImageHook = Box<dyn FnOnce() + Send>;

#[cfg(test)]
pub(crate) static FAIL_NEXT_IMAGE_SYNC: std::sync::Mutex<Vec<(std::path::PathBuf, ImageHook)>> =
    std::sync::Mutex::new(Vec::new());

static METHODS: sqlite3_io_methods = sqlite3_io_methods {
    // Later versions add shared memory and mapping, which are for the main file.
    iVersion: 1,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(sync),
    xFileSize: Some(file_size),
    xLock: Some(lock),
    xUnlock: Some(unlock),
    xCheckReservedLock: Some(check_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// The methods of the image, in tests only, so that its sync can be made to fail.
/// Everything is passed on to the normal file, as it is in production, where the
/// image is not wrapped at all. A write is not the log's append.
#[cfg(test)]
static IMAGE_METHODS: sqlite3_io_methods = sqlite3_io_methods {
    // Without shared memory SQLite keeps the wal-index in its own memory, and no
    // other connection sees it: the image must have the wal-index of the normal file.
    iVersion: 2,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(image_write),
    xTruncate: Some(truncate),
    xSync: Some(image_sync),
    xFileSize: Some(file_size),
    xLock: Some(lock),
    xUnlock: Some(unlock),
    xCheckReservedLock: Some(check_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(device_characteristics),
    xShmMap: Some(image_shm_map),
    xShmLock: Some(image_shm_lock),
    xShmBarrier: Some(image_shm_barrier),
    xShmUnmap: Some(image_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

/// Makes the VFS known to SQLite, under `NAME`.
pub fn register() {
    struct Registered;
    static ONCE: OnceLock<Registered> = OnceLock::new();
    ONCE.get_or_init(|| {
        // SAFETY: the default VFS always exists and lives for ever. Ours is a copy
        // of it, leaked for the same reason. SQLite does not modify it, except
        // `pNext`, under its own lock.
        unsafe {
            let base = sqlite3_vfs_find(ptr::null());
            let mut vfs = *base;
            vfs.zName = NAME.as_ptr();
            vfs.pNext = ptr::null_mut();
            vfs.pAppData = base.cast();
            vfs.szOsFile += size_of::<Log>() as c_int;
            vfs.xOpen = Some(open);
            let status = sqlite3_vfs_register(Box::into_raw(Box::new(vfs)), 0);
            assert_eq!(status, SQLITE_OK, "SQLite refused the VFS");
        }
        Registered
    });
}

/// Calls a method of the normal file. It has them all: it comes from SQLite.
macro_rules! base {
    ($file:expr, $method:ident $(, $arg:expr)*) => {{
        let base = base_of($file);
        match (*(*base).pMethods).$method {
            Some(f) => f(base, $($arg),*),
            None => SQLITE_IOERR_WRITE,
        }
    }};
}

// SAFETY, for all that follows: SQLite calls these functions with files that it
// opened with `open`, from one thread at a time, and not after `close`.

unsafe fn base_of(file: *mut sqlite3_file) -> *mut sqlite3_file {
    unsafe { file.cast::<Log>().add(1).cast() }
}

unsafe fn log<'a>(file: *mut sqlite3_file) -> &'a mut Log {
    unsafe { &mut *file.cast::<Log>() }
}

unsafe extern "C" fn open(
    vfs: *mut sqlite3_vfs,
    name: *const std::ffi::c_char,
    file: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    unsafe {
        let base = (*vfs).pAppData.cast::<sqlite3_vfs>();
        let Some(base_open) = (*base).xOpen else {
            return SQLITE_IOERR_WRITE;
        };
        let wal = flags & SQLITE_OPEN_WAL != 0;
        if !wal && !cfg!(test) {
            return base_open(base, name, file, flags, out_flags);
        }
        let status = base_open(base, name, base_of(file), flags, out_flags);
        if status == SQLITE_OK {
            #[cfg(test)]
            let methods = if wal { &METHODS } else { &IMAGE_METHODS };
            #[cfg(not(test))]
            let methods = &METHODS;
            let log = Log {
                methods,
                buffer: Vec::new(),
                start: 0,
                tail: None,
                page: None,
                #[cfg(test)]
                name: if name.is_null() {
                    std::path::PathBuf::new()
                } else {
                    std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
                        CStr::from_ptr(name).to_bytes(),
                    ))
                },
            };
            file.cast::<Log>().write(log);
        } else {
            // Tells SQLite not to close it.
            (*file).pMethods = ptr::null();
        }
        status
    }
}

/// Sends the buffer to the file.
unsafe fn empty(file: *mut sqlite3_file) -> c_int {
    unsafe {
        let log = log(file);
        let mut at = log.start;
        let mut status = SQLITE_OK;
        let mut rest = log.buffer.as_slice();
        while !rest.is_empty() && status == SQLITE_OK {
            // Up to the next multiple, so that no two writes share a block.
            let len = rest.len().min(MAX_WRITE - at as usize % MAX_WRITE);
            status = base!(file, xWrite, rest.as_ptr().cast(), len as c_int, at);
            at += len as i64;
            rest = &rest[len..];
        }
        log.buffer.clear();
        if status != SQLITE_OK {
            // Nothing can be appended after a hole.
            log.tail = None;
        }
        status
    }
}

/// Runs a method of the normal file once it is up to date.
macro_rules! emptied {
    ($file:expr, $method:ident $(, $arg:expr)*) => {{
        match empty($file) {
            SQLITE_OK => base!($file, $method $(, $arg)*),
            status => status,
        }
    }};
}

unsafe extern "C" fn write(
    file: *mut sqlite3_file,
    data: *const c_void,
    len: c_int,
    at: sqlite3_int64,
) -> c_int {
    unsafe {
        let log = log(file);
        let data = std::slice::from_raw_parts(data.cast::<u8>(), len as usize);
        let end = at + i64::from(len);
        let page = log.page.take();
        // The end of the page that this is the header of, if it is one.
        let header_of = page
            .filter(|&(header, _)| data.len() == PAGE_HEADER && header == at)
            .map(|(_, end)| end);
        if header_of.is_some() && !log.buffer.is_empty() {
            let from = (at - log.start) as usize;
            log.buffer[from..from + PAGE_HEADER].copy_from_slice(data);
            let is_last = data[4..8] != [0; 4];
            return if is_last { empty(file) } else { SQLITE_OK };
        }
        let before = at - PAGE_HEADER as i64;
        if log.tail == Some(before) && data.len() > PAGE_HEADER {
            if log.buffer.len() + PAGE_HEADER + data.len() > CAPACITY {
                let status = empty(file);
                if status != SQLITE_OK {
                    return status;
                }
            }
            if log.buffer.is_empty() {
                log.buffer.reserve_exact(CAPACITY);
                log.start = before;
            }
            log.buffer.extend_from_slice(&[0; PAGE_HEADER]);
            log.buffer.extend_from_slice(data);
            log.page = Some((before, end));
            log.tail = Some(end);
            return SQLITE_OK;
        }
        let status = emptied!(file, xWrite, data.as_ptr().cast(), len, at);
        if at == 0 && i64::from(len) == LOG_HEADER {
            log.tail = Some(LOG_HEADER);
        } else if header_of.is_some() {
            // Only appends write a page then its header, so this is the tail.
            log.tail = header_of;
        } else if data.len() > PAGE_HEADER {
            log.page = Some((before, end));
        }
        status
    }
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    unsafe {
        let lost = empty(file);
        let status = base!(file, xClose);
        ptr::drop_in_place(&raw mut log(file).buffer);
        #[cfg(test)]
        {
            ptr::drop_in_place(&raw mut log(file).name);
        }
        if lost == SQLITE_OK { status } else { lost }
    }
}

/// A write of the image, passed on as it is.
#[cfg(test)]
unsafe extern "C" fn image_write(
    file: *mut sqlite3_file,
    data: *const c_void,
    len: c_int,
    at: sqlite3_int64,
) -> c_int {
    unsafe { base!(file, xWrite, data, len, at) }
}

/// The shared memory of the image, passed on as it is: it is the wal-index that
/// every connection to the image shares.
#[cfg(test)]
unsafe extern "C" fn image_shm_map(
    file: *mut sqlite3_file,
    page: c_int,
    size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    unsafe { base!(file, xShmMap, page, size, extend, out) }
}

#[cfg(test)]
unsafe extern "C" fn image_shm_lock(
    file: *mut sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    unsafe { base!(file, xShmLock, offset, n, flags) }
}

#[cfg(test)]
unsafe extern "C" fn image_shm_barrier(file: *mut sqlite3_file) {
    unsafe {
        let base = base_of(file);
        if let Some(barrier) = (*(*base).pMethods).xShmBarrier {
            barrier(base);
        }
    }
}

#[cfg(test)]
unsafe extern "C" fn image_shm_unmap(file: *mut sqlite3_file, delete: c_int) -> c_int {
    unsafe { base!(file, xShmUnmap, delete) }
}

/// The sync of the image. The test seam fails it, and the hook runs first.
#[cfg(test)]
unsafe extern "C" fn image_sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    unsafe {
        let armed = {
            let mut hooks = FAIL_NEXT_IMAGE_SYNC
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let name = &log(file).name;
            hooks
                .iter()
                .position(|(p, _)| p == name)
                .map(|i| hooks.remove(i))
        };
        if let Some((_, hook)) = armed {
            hook();
            return rusqlite::ffi::SQLITE_IOERR_FSYNC;
        }
        emptied!(file, xSync, flags)
    }
}

unsafe extern "C" fn read(
    file: *mut sqlite3_file,
    data: *mut c_void,
    len: c_int,
    at: sqlite3_int64,
) -> c_int {
    unsafe { emptied!(file, xRead, data, len, at) }
}

unsafe extern "C" fn truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    unsafe { emptied!(file, xTruncate, size) }
}

unsafe extern "C" fn sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    unsafe { emptied!(file, xSync, flags) }
}

unsafe extern "C" fn file_size(file: *mut sqlite3_file, size: *mut sqlite3_int64) -> c_int {
    unsafe { emptied!(file, xFileSize, size) }
}

unsafe extern "C" fn lock(file: *mut sqlite3_file, level: c_int) -> c_int {
    unsafe { base!(file, xLock, level) }
}

unsafe extern "C" fn unlock(file: *mut sqlite3_file, level: c_int) -> c_int {
    unsafe { base!(file, xUnlock, level) }
}

unsafe extern "C" fn check_reserved_lock(file: *mut sqlite3_file, out: *mut c_int) -> c_int {
    unsafe { base!(file, xCheckReservedLock, out) }
}

unsafe extern "C" fn file_control(file: *mut sqlite3_file, op: c_int, arg: *mut c_void) -> c_int {
    unsafe { base!(file, xFileControl, op, arg) }
}

unsafe extern "C" fn sector_size(file: *mut sqlite3_file) -> c_int {
    unsafe { base!(file, xSectorSize) }
}

unsafe extern "C" fn device_characteristics(file: *mut sqlite3_file) -> c_int {
    unsafe { base!(file, xDeviceCharacteristics) }
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, OpenFlags};

    fn written_calls() -> u64 {
        let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
        io.lines()
            .find_map(|l| l.strip_prefix("syscw: "))
            .unwrap()
            .parse()
            .unwrap()
    }

    fn open(path: &std::path::Path) -> Connection {
        super::register();
        let conn =
            Connection::open_with_flags_and_vfs(path, OpenFlags::default(), super::NAME).unwrap();
        conn.execute_batch(
            "pragma cache_size = 50; pragma synchronous = normal; pragma wal_autocheckpoint = 0",
        )
        .unwrap();
        conn
    }

    #[test]
    fn appends_are_merged_and_visible_at_each_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let writer = open(&path);
        writer
            .query_row("pragma journal_mode = wal", [], |_| Ok(()))
            .unwrap();
        writer
            .execute_batch("create table t (id integer primary key, a, b)")
            .unwrap();
        let reader = open(&path);
        let sum = |c: &Connection| {
            c.query_row("select count(*), sum(a) from t", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
        };
        for round in 1..=20i64 {
            // Far more than the cache, and twice over the same pages, so that
            // SQLite also goes back to correct what it has written.
            writer.execute_batch("begin").unwrap();
            let before = written_calls();
            for i in 0..400 {
                writer
                    .execute(
                        "insert or replace into t values (?, ?, randomblob(9000))",
                        (i, round),
                    )
                    .unwrap();
            }
            let calls = written_calls() - before;
            assert!(round != 1 || calls < 100, "{calls} writes for 1200 pages");
            writer.execute("update t set a = a + 1", []).unwrap();
            writer.execute_batch("commit").unwrap();
            let expected = (400i64, 400 * (round + 1));
            assert_eq!(sum(&reader).unwrap(), expected);
            if round % 7 == 0 {
                writer
                    .query_row("pragma wal_checkpoint(restart)", [], |_| Ok(()))
                    .unwrap();
            }
            // What a crash would leave.
            let copy = dir.path().join(format!("copy{round}"));
            std::fs::copy(&path, &copy).unwrap();
            std::fs::copy(
                dir.path().join("db-wal"),
                dir.path().join(format!("copy{round}-wal")),
            )
            .unwrap();
            let copy = open(&copy);
            assert_eq!(sum(&copy).unwrap(), expected);
            let ok: String = copy
                .query_row("pragma integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ok, "ok");
        }
    }
}
