//! Upgrading an image to a later format, and the refusals around it.
//!
//! This build reads format 5 and has no steps yet. The steps the tests use stand
//! for formats 6 and 7: they are passed to `upgrade`, `Store::open_with` and
//! `check_with` as a later build would pass its own. Nothing about the format
//! that is shipped changes.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use flocon::store::check::{check, check_with};
use flocon::store::{self, Error, New, Options, ROOT, SetMode, Step, Store, Upgrade};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, types::Value};

/// How long a child may stay silent before the test fails, rather than hangs.
const WAIT: Duration = Duration::from_secs(120);
/// Rows of one MiB that the paused upgrade writes: more than the cache it runs
/// with, so that its pages reach the log before it commits.
const ROWS: i64 = 40;

/// Format 5 to 6: adds a table that says so.
fn probe(conn: &Connection) -> store::Result<()> {
    conn.execute_batch(
        "create table upgraded (what text not null);
         insert into upgraded values ('probe');",
    )?;
    Ok(())
}

/// Format 6 to 7: needs the table of `probe`, so it can only run after it.
fn second(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("insert into upgraded values ('second');")?;
    Ok(())
}

/// Format 6 to 7: changes the image, then fails. None of the change may be kept.
fn refused(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("insert into upgraded values ('refused');")?;
    Err(Error::Image("refused by the test".into()))
}

/// Format 5 to 6: creates a table, then fails. None of the change may be kept.
fn failing(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("create table upgraded (what text);")?;
    Err(Error::Image("refused by the test".into()))
}

/// Format 5 to 6: rebuilds `inode` as a later format may change its columns. The
/// triggers are taken away first, the table is copied into a new one of the same
/// definition, the old one is dropped, and the indexes and triggers are made again.
/// With foreign keys on, dropping the old table would take every link, block and
/// attribute of the image with it.
fn rebuild_inode(conn: &Connection) -> store::Result<()> {
    let definition: String = conn.query_row(
        "select sql from sqlite_schema where type = 'table' and name = 'inode'",
        [],
        |r| r.get(0),
    )?;
    let again = statements(
        conn,
        "select sql from sqlite_schema where sql is not null \
         and (type = 'trigger' or (type = 'index' and tbl_name = 'inode'))",
    )?;
    for name in statements(
        conn,
        "select name from sqlite_schema where type = 'trigger'",
    )? {
        conn.execute_batch(&format!("drop trigger \"{name}\";"))?;
    }
    conn.execute_batch(&definition.replacen("inode (", "inode_new (", 1))?;
    conn.execute_batch(
        "insert into inode_new select * from inode;
         drop table inode;
         alter table inode_new rename to inode;",
    )?;
    for sql in again {
        conn.execute_batch(&sql)?;
    }
    Ok(())
}

fn statements(conn: &Connection, sql: &str) -> store::Result<Vec<String>> {
    Ok(conn
        .prepare(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Format 5 to 6: leaves a link to an inode that does not exist.
fn dangling(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("insert into link values (999, 998, 'dangling');")?;
    Ok(())
}

/// Format 5 to 6: drops a trigger of the blocks, which the image must keep.
fn dropping_a_trigger(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("drop trigger block_range_insert;")?;
    Ok(())
}

/// Format 5 to 6: commits, then fails. The commit is refused while the steps run,
/// so the image is unchanged, and the error says so.
fn commit_then_fail(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("create table upgraded (what text); commit;")?;
    Err(Error::Image("refused by the test".into()))
}

/// Format 5 to 6: commits, which the upgrade refuses, and its error is returned.
fn committing(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("create table upgraded (what text); commit;")?;
    Ok(())
}

/// Format 5 to 6: ignores the refused commit, and begins a transaction of its own.
fn ignoring_a_refused_commit(conn: &Connection) -> store::Result<()> {
    let _ = conn.execute_batch("create table upgraded (what text); commit;");
    conn.execute_batch("begin; create table upgraded_too (what text);")?;
    Ok(())
}

/// Format 5 to 6: rolls the transaction back, and returns without error.
fn rolling_back(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("create table upgraded (what text); rollback;")?;
    Ok(())
}

/// Format 5 to 6: rolls the transaction back, then writes outside one.
fn rolling_back_then_writing(conn: &Connection) -> store::Result<()> {
    conn.execute_batch(
        "create table upgraded (what text); rollback; create table after_rollback (what text);",
    )?;
    Ok(())
}

/// Format 5 to 6: rolls the transaction back, then begins another one and writes.
fn rolling_back_and_beginning(conn: &Connection) -> store::Result<()> {
    conn.execute_batch(
        "create table upgraded (what text); rollback; begin; create table after_rollback (what text);",
    )?;
    Ok(())
}

/// Format 5 to 6: fills the image up to its current size, then writes more than fits.
fn filling_the_image(conn: &Connection) -> store::Result<()> {
    conn.execute_batch("create table upgraded (what blob);")?;
    let pages: i64 = conn.query_row("pragma page_count", [], |row| row.get(0))?;
    conn.pragma_update(None, "max_page_count", pages)?;
    conn.execute("insert into upgraded values (zeroblob(1048576))", [])?;
    Ok(())
}

/// Format 5 to 6: a table of `ROWS` rows of one MiB. With `pause`, the upgrade
/// stops at each point until the test lets it go on, or kills it: its writes are
/// never committed unless it finishes.
fn fill(conn: &Connection, pause: bool) -> store::Result<()> {
    announce("started");
    conn.execute_batch("create table work (n integer primary key, data blob not null);")?;
    point(pause, 0);
    for n in 1..=ROWS {
        conn.execute("insert into work values (?1, zeroblob(1048576))", [n])?;
        point(pause, n);
    }
    Ok(())
}

fn paused(conn: &Connection) -> store::Result<()> {
    fill(conn, true)
}

fn running(conn: &Connection) -> store::Result<()> {
    fill(conn, false)
}

fn announce(what: &str) {
    println!("<<{what}>>");
    std::io::stdout().flush().unwrap();
}

/// A point of a paused upgrade, after `n` rows. It waits for a line of the test,
/// which lets it go on. The test kills it instead, while it waits here.
fn point(pause: bool, n: i64) {
    if !pause {
        return;
    }
    announce(&format!("point {n}"));
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
        std::process::exit(3);
    }
}

/// Not a test of its own: the upgrade that the tests below run in a child process,
/// and kill. It does nothing unless the child is started.
#[test]
fn child_upgrade() {
    let Some(path) = std::env::var_os("FLOCON_UPGRADE_CHILD") else {
        return;
    };
    let mode = std::env::var("FLOCON_UPGRADE_MODE").unwrap_or_default();
    let steps: &[Step] = if mode == "paused" {
        &[paused as Step]
    } else {
        &[running as Step]
    };
    let done = store::upgrade(Path::new(&path), steps).unwrap();
    announce(&format!("done {}", done.to));
    if mode == "held" {
        // Waits once the upgrade has returned: a kill here finds the image it left.
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
}

/// An upgrade that runs in a child process, which the test can stop at a point or
/// kill at any moment. It is killed when dropped, so no test leaves one behind.
struct Upgrading {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Upgrading {
    fn start(path: &Path, mode: &str) -> Upgrading {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "child_upgrade",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FLOCON_UPGRADE_CHILD", path)
            .env("FLOCON_UPGRADE_MODE", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = channel();
        // The reader ends with the child's output: a silent child then fails the
        // test after `WAIT`, and does not hang it.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Upgrading {
            child,
            input,
            lines,
        }
    }

    /// Follows the child's output up to a line with `marker`. Each point before it
    /// is let go on. The child then waits at `marker`, with its input still open.
    fn reach(&mut self, marker: &str) {
        loop {
            let line = match self.lines.recv_timeout(WAIT) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => panic!("no {marker} within {WAIT:?}"),
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("the upgrade ended before {marker}")
                }
            };
            if line.contains(marker) {
                return;
            }
            if line.contains("<<point ") {
                writeln!(self.input.as_mut().unwrap(), "go").unwrap();
            }
        }
    }

    /// Kills the child where it is, with its input still open: it is killed, not let go.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Upgrading {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Image {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

/// A place for an image called `name`, which is not created yet.
fn empty_image(name: &str) -> Image {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join(name);
    Image { _dir: dir, path }
}

fn new_entry(mode: u32) -> New<'static> {
    New {
        mode,
        ..New::default()
    }
}

/// An image of the format this build reads, with every kind of entry: nested
/// directories, a file with a hole, a hard link, a symbolic link and extended attributes.
fn populated_named(name: &str) -> Image {
    let image = empty_image(name);
    store::create(&image.path, 0o755, 0, 0).unwrap();
    let store = Store::open(&image.path, Options::default()).unwrap();
    let dir = store
        .create(ROOT, b"d", &new_entry(libc::S_IFDIR | 0o755))
        .unwrap()
        .ino;
    let file = store
        .create(dir, b"data", &new_entry(libc::S_IFREG | 0o640))
        .unwrap()
        .ino;
    let body: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    store.write_file(file, 0, &body, false).unwrap();
    store.write_file(file, 300_000, b"tail", false).unwrap();
    store.link(file, dir, b"hard").unwrap();
    store
        .create(
            ROOT,
            b"sym",
            &New {
                mode: libc::S_IFLNK | 0o777,
                target: b"d/data",
                ..New::default()
            },
        )
        .unwrap();
    store
        .setxattr(file, b"user.note", b"kept", SetMode::Any, false)
        .unwrap();
    store
        .setxattr(ROOT, b"user.root", b"also", SetMode::Any, false)
        .unwrap();
    store.close().unwrap();
    image
}

fn populated() -> Image {
    populated_named("image")
}

fn copy_of(image: &Image) -> Image {
    let copy = empty_image("image");
    std::fs::copy(&image.path, &copy.path).unwrap();
    copy
}

/// Every row of the tables that keep the files, in key order: what an upgrade must not change.
type Rows = Vec<(String, Vec<Vec<Value>>)>;

fn rows(path: &Path) -> Rows {
    let conn = Connection::open(path).unwrap();
    [
        ("inode", "id"),
        ("link", "parent_id, name"),
        ("block", "id"),
        ("xattr", "inode_id, name"),
    ]
    .into_iter()
    .map(|(table, order)| {
        let mut query = conn
            .prepare(&format!("select * from {table} order by {order}"))
            .unwrap();
        let width = query.column_count();
        let rows: Vec<Vec<Value>> = query
            .query_map([], |r| {
                (0..width)
                    .map(|i| r.get::<_, Value>(i))
                    .collect::<rusqlite::Result<_>>()
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        (table.to_string(), rows)
    })
    .collect()
}

/// One value of an image, read through a connection of the test's own.
fn query<T: rusqlite::types::FromSql>(path: &Path, sql: &str) -> T {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn format_on_disk(path: &Path) -> i64 {
    query(path, "pragma user_version")
}

fn table_exists(path: &Path, name: &str) -> bool {
    let found: i64 = query(
        path,
        &format!("select count(*) from sqlite_schema where type = 'table' and name = '{name}'"),
    );
    found == 1
}

/// What the steps of `probe` and `second` wrote into their table, in order.
fn upgraded_rows(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut query = conn
        .prepare("select what from upgraded order by rowid")
        .unwrap();
    query
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The steps that a build reads `format` with, out of the two the tests have.
fn steps_to(format: i64) -> &'static [Step] {
    const ALL: &[Step] = &[probe as Step, second as Step];
    assert!((5..=7).contains(&format), "format {format}");
    &ALL[..(format - 5) as usize]
}

/// The image is usable as it is: it checks clean, opens with the version that
/// reads its format, and holds what it held before.
fn assert_usable(path: &Path, before: &Rows) {
    let format = format_on_disk(path);
    assert_eq!(query::<String>(path, "pragma integrity_check"), "ok");
    assert_eq!(
        check_with(path, steps_to(format)).unwrap(),
        Vec::<String>::new(),
        "format {format}"
    );
    Store::open_with(path, Options::default(), steps_to(format))
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(&rows(path), before, "format {format}");
}

/// Kills a paused upgrade while it waits at `point`, after that many rows.
fn kill_at(path: &Path, point: i64) {
    let mut child = Upgrading::start(path, "paused");
    child.reach(&format!("<<point {point}>>"));
    if point >= 24 {
        // More than the cache of the upgrade holds, so its pages are in the log,
        // not yet committed: this is what a partial upgrade looks like on disk.
        let log = std::fs::metadata(with_suffix(path, "-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(
            log >= 8 << 20,
            "only {log} bytes in the log at point {point}"
        );
    }
    child.kill();
}

fn flocon(command: &str, image: &Path, rest: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flocon"))
        .arg(command)
        .arg(image)
        .args(rest)
        .output()
        .unwrap()
}

#[test]
fn an_upgrade_keeps_every_file_attribute_and_link() {
    let image = populated();
    let before = rows(&image.path);
    assert_eq!(format_on_disk(&image.path), 5);
    let upgrade = store::upgrade(&image.path, &[probe as Step]).unwrap();
    assert_eq!(upgrade, Upgrade { from: 5, to: 6 });
    assert_eq!(format_on_disk(&image.path), 6);
    assert!(table_exists(&image.path, "upgraded"));
    assert_eq!(rows(&image.path), before);
    assert_eq!(query::<String>(&image.path, "pragma integrity_check"), "ok");

    // Read through the version that reads format 6: every file is as it was.
    let store = Store::open_with(&image.path, Options::default(), &[probe as Step]).unwrap();
    let dir = store.lookup(ROOT, b"d").unwrap().unwrap();
    let file = store.lookup(dir.ino, b"data").unwrap().unwrap();
    let hard = store.lookup(dir.ino, b"hard").unwrap().unwrap();
    assert_eq!(hard.ino, file.ino);
    assert_eq!(file.nlink, 2);
    assert_eq!(file.size, 300_004);
    let mut head = Vec::new();
    store.read_file(file.ino, 0, 5, &mut head).unwrap();
    assert_eq!(head, [0, 1, 2, 3, 4]);
    let mut tail = Vec::new();
    store.read_file(file.ino, 300_000, 4, &mut tail).unwrap();
    assert_eq!(tail, b"tail");
    let sym = store.lookup(ROOT, b"sym").unwrap().unwrap();
    assert_eq!(store.readlink(sym.ino).unwrap(), b"d/data");
    assert_eq!(store.getxattr(file.ino, b"user.note").unwrap(), b"kept");
    assert_eq!(store.getxattr(ROOT, b"user.root").unwrap(), b"also");
    store.close().unwrap();
    assert_eq!(rows(&image.path), before);

    // Once is enough.
    assert_eq!(
        store::upgrade(&image.path, &[probe as Step]).unwrap(),
        Upgrade { from: 6, to: 6 }
    );
}

#[test]
fn the_steps_of_an_upgrade_run_in_order() {
    let image = populated();
    let before = rows(&image.path);
    let steps: &[Step] = &[probe as Step, second as Step];
    assert_eq!(
        store::upgrade(&image.path, steps).unwrap(),
        Upgrade { from: 5, to: 7 }
    );
    assert_eq!(format_on_disk(&image.path), 7);
    assert_eq!(upgraded_rows(&image.path), ["probe", "second"]);
    assert_usable(&image.path, &before);
}

#[test]
fn an_upgrade_runs_only_the_steps_the_image_lacks() {
    let image = populated();
    let before = rows(&image.path);
    assert_eq!(
        store::upgrade(&image.path, &[probe as Step]).unwrap(),
        Upgrade { from: 5, to: 6 }
    );
    let steps: &[Step] = &[probe as Step, second as Step];
    assert_eq!(
        store::upgrade(&image.path, steps).unwrap(),
        Upgrade { from: 6, to: 7 }
    );
    // `probe` would fail here: its table exists already.
    assert_eq!(upgraded_rows(&image.path), ["probe", "second"]);
    assert_usable(&image.path, &before);
}

#[test]
fn a_failing_step_keeps_the_image_as_it_was() {
    let image = populated();
    let before = rows(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[failing as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("refused by the test"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(
        !table_exists(&image.path, "upgraded"),
        "the step's table was kept"
    );
    assert_usable(&image.path, &before);
}

#[test]
fn a_failing_second_step_keeps_the_first_one_out_too() {
    let image = populated();
    let before = rows(&image.path);
    let steps: &[Step] = &[probe as Step, refused as Step];
    let Err(Error::Image(message)) = store::upgrade(&image.path, steps) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("refused by the test"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(
        !table_exists(&image.path, "upgraded"),
        "the first step's table was kept"
    );
    assert_usable(&image.path, &before);
}

#[test]
fn a_step_that_commits_is_refused_and_leaves_no_trace() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[committing as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("tried to commit"), "{message}");
    assert!(message.contains("unchanged"), "{message}");
    // The format is the last change of an upgrade: it was not made.
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn a_step_that_ignores_a_refused_commit_is_still_refused() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) =
        store::upgrade(&image.path, &[ignoring_a_refused_commit as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("tried to commit"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert!(!table_exists(&image.path, "upgraded_too"));
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn a_step_that_rolls_back_is_refused_and_leaves_no_trace() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[rolling_back as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("unchanged"), "{message}");
    assert!(message.contains("rolled back the transaction"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert_eq!(bytes(&image.path), before);
}

/// A write after the rollback is outside any transaction, so its commit is refused,
/// and the image stays byte for byte the same.
#[test]
fn a_step_that_writes_after_its_rollback_leaves_no_trace() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) =
        store::upgrade(&image.path, &[rolling_back_then_writing as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("unchanged"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert!(!table_exists(&image.path, "after_rollback"));
    assert_eq!(bytes(&image.path), before);
}

/// A step that rolls back and then begins a transaction of its own is still refused:
/// the upgrade must not commit that transaction.
#[test]
fn a_step_that_rolls_back_and_begins_again_is_refused() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) =
        store::upgrade(&image.path, &[rolling_back_and_beginning as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("rolled back the transaction"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert!(!table_exists(&image.path, "after_rollback"));
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn a_step_that_fills_the_image_leaves_it_unchanged() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[filling_the_image as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("unchanged"), "{message}");
    assert!(message.contains("full"), "{message}");
    assert!(!message.contains("ended the transaction"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn a_killed_upgrade_leaves_a_usable_old_image_at_every_point_before_its_commit() {
    let source = populated();
    let before = rows(&source.path);
    for point in [0, 1, 2, 3, 10, 24, 30, ROWS] {
        let copy = copy_of(&source);
        kill_at(&copy.path, point);
        assert_eq!(format_on_disk(&copy.path), 5, "killed at point {point}");
        assert!(
            !table_exists(&copy.path, "work"),
            "killed at point {point}: rows of the upgrade are visible"
        );
        assert_usable(&copy.path, &before);
        // Killed upgrades are made again, from the start, and the rows are not in the way.
        assert_eq!(
            store::upgrade(&copy.path, &[running as Step]).unwrap(),
            Upgrade { from: 5, to: 6 }
        );
        assert_eq!(query::<i64>(&copy.path, "select count(*) from work"), ROWS);
        assert_usable(&copy.path, &before);
    }
}

/// Kills an upgrade at a series of moments from its start until after it is
/// probably done. Whichever moment it is, the image is the old one or the new one,
/// and usable as that one.
#[test]
fn a_killed_upgrade_leaves_the_old_or_the_new_image_at_any_moment() {
    let source = populated();
    let before = rows(&source.path);
    for millis in [0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512] {
        let copy = copy_of(&source);
        let mut child = Upgrading::start(&copy.path, "running");
        child.reach("<<started>>");
        std::thread::sleep(Duration::from_millis(millis));
        child.kill();
        let format = format_on_disk(&copy.path);
        // The rows of the upgrade are there with the new format, and not before it.
        match format {
            5 => assert!(
                !table_exists(&copy.path, "work"),
                "format 5 after a kill at {millis} ms, with rows of the upgrade"
            ),
            6 => assert_eq!(
                query::<i64>(&copy.path, "select count(*) from work"),
                ROWS,
                "format 6 after a kill at {millis} ms"
            ),
            other => panic!("format {other} after a kill at {millis} ms"),
        }
        assert_usable(&copy.path, &before);
    }
}

#[test]
fn an_upgrade_needs_the_image_to_itself() {
    let image = populated();
    let before = bytes(&image.path);
    let store = Store::open(&image.path, Options::default()).unwrap();
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[probe as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("already in use"), "{message}");
    store.close().unwrap();
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn an_image_of_an_older_format_is_refused_with_the_command_that_upgrades_it() {
    let image = populated_named("it's an image");
    let before = bytes(&image.path);
    let canonical = std::fs::canonicalize(&image.path).unwrap();
    let quoted = canonical.display().to_string().replace('\'', r"'\''");
    let command = format!("flocon upgrade '{quoted}'");
    let Err(Error::Image(message)) =
        Store::open_with(&image.path, Options::default(), &[probe as Step])
    else {
        panic!("the image was opened")
    };
    assert!(message.contains(&command), "{message}");
    let Err(Error::Image(message)) = check_with(&image.path, &[probe as Step]) else {
        panic!("the image was checked")
    };
    assert!(message.contains(&command), "{message}");
    assert_eq!(bytes(&image.path), before);
}

#[test]
fn the_command_leaves_a_current_image_alone() {
    let image = populated();
    let before = bytes(&image.path);
    let out = flocon("upgrade", &image.path, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("already in format 5"), "{stderr}");
    assert_eq!(bytes(&image.path), before);
}

/// Mount, virtiofs, check and upgrade open an image before they touch anything.
/// An image of an older format than the oldest one upgraded, and one of a newer
/// format, are refused by each of them, and stay as they were.
#[test]
fn refused_images_are_untouched_by_every_command() {
    // Older than the oldest format that is upgraded.
    let older = populated();
    Connection::open(&older.path)
        .unwrap()
        .pragma_update(None, "user_version", 4)
        .unwrap();
    // Newer than this version: written by the steps of a later build.
    let newer = populated();
    store::upgrade(&newer.path, &[probe as Step]).unwrap();

    for (image, reason) in [(&older, "cannot upgrade"), (&newer, "newer")] {
        let before = bytes(&image.path);
        let work = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let mnt = work.path().join("mnt");
        let sock = work.path().join("sock");
        std::fs::create_dir(&mnt).unwrap();
        let outs = [
            ("mount", flocon("mount", &image.path, &[mnt.as_path()])),
            (
                "virtiofs",
                flocon("virtiofs", &image.path, &[sock.as_path()]),
            ),
            ("check", flocon("check", &image.path, &[])),
            ("upgrade", flocon("upgrade", &image.path, &[])),
        ];
        for (command, out) in outs {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{command} went through");
            assert!(stderr.contains(reason), "{command}: {stderr}");
        }
        assert_eq!(bytes(&image.path), before);
        assert!(!sock.exists());
        assert_eq!(std::fs::read_dir(&mnt).unwrap().count(), 0);
    }
}

#[test]
fn the_command_refuses_a_file_that_is_not_an_image() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join("x");
    std::fs::write(&path, vec![b'x'; 9000]).unwrap();
    let out = flocon("upgrade", &path, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("not a Flocon image"), "{stderr}");
    assert_eq!(std::fs::read(&path).unwrap(), vec![b'x'; 9000]);
}

/// An upgrade gets the checks of `open`: an image without the triggers of its
/// blocks is refused by both, and left as it was.
#[test]
fn an_upgrade_refuses_what_open_refuses() {
    let image = populated();
    Connection::open(&image.path)
        .unwrap()
        .execute_batch("drop trigger block_range_insert;")
        .unwrap();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[probe as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("has no triggers"), "{message}");
    let Err(Error::Image(message)) = Store::open(&image.path, Options::default()) else {
        panic!("the image was opened")
    };
    assert!(message.contains("has no triggers"), "{message}");
    assert_eq!(bytes(&image.path), before);
}

/// A kill after the upgrade has returned finds the complete new image.
#[test]
fn a_kill_after_the_upgrade_returns_leaves_the_new_image() {
    let source = populated();
    let before = rows(&source.path);
    let copy = copy_of(&source);
    let mut child = Upgrading::start(&copy.path, "held");
    child.reach("<<done 6>>");
    child.kill();
    assert_eq!(format_on_disk(&copy.path), 6);
    assert_eq!(query::<i64>(&copy.path, "select count(*) from work"), ROWS);
    assert_usable(&copy.path, &before);
}

/// A rebuild of a table keeps every row: with foreign keys on, the drop of the old
/// table would take the links, blocks and attributes of the files with it.
#[test]
fn a_rebuilding_step_keeps_every_row() {
    let image = populated();
    let before = rows(&image.path);
    assert_eq!(
        store::upgrade(&image.path, &[rebuild_inode as Step]).unwrap(),
        Upgrade { from: 5, to: 6 }
    );
    assert_eq!(rows(&image.path), before);
    assert_usable(&image.path, &before);
}

/// A step that leaves a row referencing nothing is refused, and the image stays as it was.
#[test]
fn a_dangling_row_is_refused_and_the_image_unchanged() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[dangling as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("link"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert_eq!(bytes(&image.path), before);
}

/// A step that drops a trigger of the blocks is refused, and the image stays as it was.
#[test]
fn a_step_that_drops_a_trigger_is_refused_and_the_image_unchanged() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[dropping_a_trigger as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(
        message.contains("without the triggers of its blocks"),
        "{message}"
    );
    assert_eq!(format_on_disk(&image.path), 5);
    assert_eq!(bytes(&image.path), before);
}

/// A crash leaves a log beside the image. A refused image is kept as it is, log
/// and all: no command that refuses it copies the log into it, or deletes the log.
#[test]
fn a_refused_image_keeps_its_log() {
    for (format, reason) in [(4, "cannot upgrade"), (6, "newer")] {
        let image = populated();
        let wal = with_suffix(&image.path, "-wal");
        {
            let conn = Connection::open(&image.path).unwrap();
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .unwrap();
            conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
            // A change that is in the log only, as a crash before a copy leaves it.
            conn.pragma_update(None, "user_version", format).unwrap();
        }
        assert!(!bytes(&wal).is_empty(), "the log is empty");
        let before_image = bytes(&image.path);
        let before_wal = bytes(&wal);

        let work = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let mnt = work.path().join("mnt");
        let sock = work.path().join("sock");
        std::fs::create_dir(&mnt).unwrap();
        let outs = [
            ("mount", flocon("mount", &image.path, &[mnt.as_path()])),
            (
                "virtiofs",
                flocon("virtiofs", &image.path, &[sock.as_path()]),
            ),
            ("check", flocon("check", &image.path, &[])),
            ("upgrade", flocon("upgrade", &image.path, &[])),
        ];
        for (command, out) in outs {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{command} went through");
            assert!(stderr.contains(reason), "{command}: {stderr}");
        }
        assert_eq!(bytes(&image.path), before_image, "format {format}");
        assert_eq!(bytes(&wal), before_wal, "format {format}");
    }
}

/// A path that is not UTF-8 cannot be quoted in a message: the message names the
/// command without a path, rather than a wrong one.
#[test]
fn a_path_that_is_not_utf8_is_named_without_a_quoted_path() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = dir.path().join(std::ffi::OsStr::from_bytes(b"image-\xff"));
    store::create(&path, 0o755, 0, 0).unwrap();
    let Err(Error::Image(message)) = Store::open_with(&path, Options::default(), &[probe as Step])
    else {
        panic!("the image was opened")
    };
    assert!(message.contains("`flocon upgrade`"), "{message}");
}

/// A step that commits and then fails: its commit is refused, so it leaves no trace,
/// and the error says that the image is unchanged.
#[test]
fn a_step_that_commits_and_then_fails_leaves_no_trace() {
    let image = populated();
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[commit_then_fail as Step])
    else {
        panic!("the upgrade went through")
    };
    assert!(message.contains("unchanged"), "{message}");
    assert!(!message.contains("ended the transaction"), "{message}");
    assert_eq!(format_on_disk(&image.path), 5);
    assert!(!table_exists(&image.path, "upgraded"));
    assert_eq!(bytes(&image.path), before);
}

/// A row that references nothing before the upgrade is refused before any step
/// runs, and the message names the check of the version that reads the image.
#[test]
fn an_image_that_already_has_a_dangling_row_is_refused_before_the_steps() {
    let image = populated();
    {
        let conn = Connection::open(&image.path).unwrap();
        conn.pragma_update(None, "foreign_keys", false).unwrap();
        conn.execute_batch("insert into link values (999, 998, 'dangling');")
            .unwrap();
    }
    let before = bytes(&image.path);
    let Err(Error::Image(message)) = store::upgrade(&image.path, &[probe as Step]) else {
        panic!("the upgrade went through")
    };
    assert!(
        message.contains("already has a row of table link"),
        "{message}"
    );
    assert!(message.contains("flocon check"), "{message}");
    assert!(
        message.contains("copy the files to a new image"),
        "{message}"
    );
    assert!(!table_exists(&image.path, "upgraded"));
    assert_eq!(bytes(&image.path), before);
}

/// `check` reads an image of a format it does not read as it is: the plain check
/// of the build refuses it too.
#[test]
fn check_refuses_an_image_of_another_format_and_leaves_it() {
    let image = populated();
    let before = bytes(&image.path);
    assert!(check(&image.path).unwrap().is_empty());
    let Err(Error::Image(message)) = check_with(&image.path, &[probe as Step]) else {
        panic!("the image was checked")
    };
    assert!(message.contains("flocon upgrade"), "{message}");
    assert_eq!(bytes(&image.path), before);
}

/// An image in rollback-journal mode is one that `mount` refuses, so `upgrade` must
/// refuse it too, also when it is already in the current format: it must not say the
/// image is ready. The image is left as it was.
#[test]
fn an_image_outside_wal_mode_is_refused_and_not_reported_ready() {
    let image = populated();
    let mode: String = rusqlite::Connection::open(&image.path)
        .unwrap()
        .query_row("pragma journal_mode = delete", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let before = bytes(&image.path);
    assert!(Store::open(&image.path, Options::default()).is_err());
    let cases: [&[Step]; 2] = [&[], &[probe as Step]];
    for steps in cases {
        let Err(Error::Image(message)) = store::upgrade(&image.path, steps) else {
            panic!("the upgrade reported an image that the mount refuses as ready")
        };
        assert!(message.contains("not in WAL mode"), "{message}");
        assert_eq!(format_on_disk(&image.path), 5);
        assert!(!table_exists(&image.path, "upgraded"));
        assert_eq!(bytes(&image.path), before);
    }
}
