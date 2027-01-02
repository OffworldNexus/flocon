#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.12"
# dependencies = []
# ///
"""Throwaway prototypes of composable images (issue #33, step S2), not part of Flocon or of its suite.

The three approaches that fit the pipeline are written as SQL on the tables of `src/store/schema.rs`, with the
images of `bench/run stack`. Figures are the costs inside SQLite: pages written to the log, rows, time, memory.
No mount, no Rust, no flush of the disk. See docs/development/composable-images.md.

    bin/heavy bash -c 'ulimit -n 100000 && bench/compose.py --dir /an/empty/directory --packages 100,1000,10000 --big-mib 1024'

At 10,000 packages, approach 2 holds 30,000 files open: hence the `ulimit`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import sqlite3
import struct
import subprocess
import sys
import time
from collections.abc import Callable, Iterable
from pathlib import Path
from typing import Any

from floconbench.inner.stack import content, plan

REPO = Path(__file__).resolve().parent.parent
SCHEMA = re.search(r'const SCHEMA: &str = "(.*?)\n";', (REPO / "src/store/schema.rs").read_text(), re.S)[1]
PAGE = 4096
FRAME = PAGE + 24  # a page in the -wal, with its header
MIB = 2**20
DIR, FILE = 0o040755, 0o100644
LAYER = 48  # approach 1: a file's number is its layer above this bit, and its id below
SPLIT = 128  # approach 3: names in one node of a split directory


def connect(path: Path, schema: str | None = None, cache_kib: int = 16384) -> sqlite3.Connection:
    """A connection with Flocon's settings. With `schema`, a new image."""
    conn = sqlite3.connect(path, isolation_level=None)
    if schema is not None:
        conn.executescript(f"pragma page_size={PAGE}; pragma auto_vacuum=incremental; pragma journal_mode=wal;")
    conn.executescript(
        f"pragma synchronous=normal; pragma foreign_keys=on; pragma cache_size=-{cache_kib};"
        "pragma temp_store=memory; pragma wal_autocheckpoint=0;"
    )
    if schema is not None:
        conn.executescript(schema)
    return conn


def checkpoint(conn: sqlite3.Connection) -> None:
    busy = conn.execute("pragma wal_checkpoint(truncate)").fetchall()[0][0]
    assert not busy, "the log was not emptied: the page counts would be wrong"


def measured(conn: sqlite3.Connection, path: Path, change: Callable[[], Any]) -> dict[str, float]:
    """One transaction: its time, the pages it wrote to the log, and the rows it changed."""
    checkpoint(conn)
    rows = conn.total_changes
    start = time.perf_counter()
    conn.execute("begin immediate")
    change()
    conn.execute("commit")
    ms = (time.perf_counter() - start) * 1000
    wal = Path(f"{path}-wal")
    size = wal.stat().st_size if wal.exists() else 0
    return {"ms": round(ms, 3), "pages": max(0, size - 32) // FRAME, "rows": conn.total_changes - rows}


def committed(conn: sqlite3.Connection, path: Path, change: Callable[[], Any]) -> None:
    """One transaction, as `measured`, without a figure."""
    conn.execute("begin immediate")
    change()
    conn.execute("commit")


def timed(function: Callable[[], Any]) -> float:
    start = time.perf_counter()
    function()
    return (time.perf_counter() - start) * 1000


def per_item_us(items: list[Any], function: Callable[[Any], Any]) -> float:
    return round(timed(lambda: [function(item) for item in items]) * 1000 / len(items), 1)


def add_inode(conn: sqlite3.Connection, ino: int | None, mode: int, size: int = 0) -> int:
    now = time.time_ns()
    return conn.execute(
        "insert into inode (id, mode, uid, gid, size, rdev, atime, mtime, ctime, btime)"
        " values (?,?,0,0,?,0,?,?,?,?)",
        (ino, mode, size, now, now, now, now),
    ).lastrowid


def add_link(conn: sqlite3.Connection, parent: int, name: str, child: int) -> None:
    conn.execute("insert into link values (?,?,?)", (parent, child, name))


def add_blocks(conn: sqlite3.Connection, ino: int, data: bytes) -> None:
    for first in range(0, len(data), MIB):
        piece = data[first : first + MIB]
        conn.execute(
            "insert into block (inode_id, first_byte, last_byte, data) values (?,?,?,?)",
            (ino, first, first + len(piece) - 1, piece),
        )


def write_image(path: Path, files: Iterable[tuple[str, bytes]]) -> None:
    """A package: an image of the present format that holds `files`."""
    conn = connect(path, SCHEMA)
    conn.execute("pragma synchronous=off")
    conn.execute("begin")
    add_inode(conn, 1, DIR)
    dirs = {"": 1}
    for name, data in files:
        parent = ""
        for part in name.split("/")[:-1]:
            child = f"{parent}/{part}" if parent else part
            if child not in dirs:
                dirs[child] = add_inode(conn, None, DIR)
                add_link(conn, dirs[parent], part, dirs[child])
            parent = child
        ino = add_inode(conn, None, FILE, len(data))
        add_link(conn, dirs[parent], name.rsplit("/", 1)[-1], ino)
        add_blocks(conn, ino, data)
    conn.execute("commit")
    conn.close()


def package_files(index: int, changed: str | None = None) -> Iterable[tuple[str, bytes]]:
    for path, size in plan(index):
        data = content(index, path, size)
        yield path, data[::-1] if path == changed else data


def package(root: Path, index: int) -> Path:
    return root / "packages" / f"{index // 1000:02}" / f"{index:05}.flocon"


def open_package(root: Path, index: int, immutable: bool = False) -> sqlite3.Connection:
    mode = "mode=ro&immutable=1" if immutable else "mode=ro"
    conn = sqlite3.connect(f"file:{package(root, index)}?{mode}", uri=True, isolation_level=None)
    conn.execute("pragma cache_size=-64")
    return conn


# --- Approach 1: layers in one store ---------------------------------------------------------------

LAYERS_SCHEMA = (
    SCHEMA
    + """
alter table inode add column origin integer;  -- the first inode this one is a copy of
alter table block add column source integer;  -- a reference: these bytes are that inode's
create index idx_inode_origin on inode(origin) where origin is not null;
create table layer (id integer primary key, frozen integer not null);
create table stack (id integer primary key, deleted integer not null default 0);
create table stack_layer (stack integer, pos integer, layer integer, primary key (stack, pos)) without rowid;
"""
)


class Layers:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.conn = connect(path, LAYERS_SCHEMA)
        self.conn.execute("insert into stack (id) values (1)")
        self.top = 0

    def add_layer(self, layer: int, stack: int = 1, frozen: bool = True) -> None:
        self.conn.execute("insert into layer values (?,?)", (layer, frozen))
        self.conn.execute(
            "insert into stack_layer select ?, ifnull(max(pos), 0) + 1, ? from stack_layer where stack = ?",
            (stack, layer, stack),
        )

    def arrive(self, layer: int, source: Path, run: Callable[..., Any] = measured) -> Any:
        """A package is imported: all its rows are written again under a layer number."""
        conn, offset = self.conn, layer << LAYER
        conn.execute("attach ? as p", (str(source),))

        def copy() -> None:
            conn.execute(
                "insert into inode (id, mode, uid, gid, size, rdev, atime, mtime, ctime, btime)"
                " select id + ?, mode, uid, gid, size, rdev, atime, mtime, ctime, btime from p.inode",
                (offset,),
            )
            conn.execute("insert into link select parent_id + ?1, child_id + ?1, name from p.link", (offset,))
            conn.execute(
                "insert into block (inode_id, first_byte, last_byte, data)"
                " select inode_id + ?, first_byte, last_byte, data from p.block",
                (offset,),
            )
            self.add_layer(layer)

        result = run(conn, self.path, copy)
        conn.execute("detach p")
        return result


class View:
    """The merged directories of a stack, built when first opened and kept in memory."""

    def __init__(self, conn: sqlite3.Connection, stack: int) -> None:
        self.conn = conn
        rows = conn.execute("select layer, pos from stack_layer where stack = ? order by pos desc", (stack,))
        self.pos = dict(rows.fetchall())
        self.dirs: dict[int, dict[str, list[int]]] = {}
        self.root = [(layer << LAYER) + 1 for layer in self.pos]

    def listing(self, ids: list[int]) -> dict[str, list[int]]:
        """The names of the directory that these inodes make, top first."""
        found = self.dirs.get(ids[0])
        if found is None:
            found = self.dirs[ids[0]] = {}
            for ino in ids:
                for name, child in self.conn.execute("select name, child_id from link where parent_id = ?", (ino,)):
                    found.setdefault(name, []).append(child)
        return found

    def newest(self, ino: int) -> int:
        """The highest copy of a file in this stack: all its names lead to it."""
        best, best_pos = ino, 0
        for (copy,) in self.conn.execute("select id from inode where origin = ?", (ino,)):
            pos = self.pos.get(copy >> LAYER, 0)
            if pos > best_pos:
                best, best_pos = copy, pos
        return best

    def lookup(self, path: str) -> Any:
        ids = self.root
        for part in path.split("/"):
            ids = self.listing(ids)[part]
        return self.conn.execute("select * from inode where id = ?", (self.newest(ids[0]),)).fetchone()


def copy_up_layers(store: Layers, top: int, ino: int, offset: int) -> None:
    """One byte of a lower file changes: an inode row in the top, references, and a block of one byte."""
    conn = store.conn
    mode, size = conn.execute("select mode, size from inode where id = ?", (ino,)).fetchone()
    copy = conn.execute("select ifnull(max(id), ?1) + 1 from inode where id between ?1 and ?2",
                        (top << LAYER, ((top + 1) << LAYER) - 1)).fetchone()[0]  # fmt: skip
    add_inode(conn, copy, mode, size)
    conn.execute("update inode set origin = ? where id = ?", (ino, copy))
    refer(conn, copy, size, offset, "source", (ino,))


def refer(conn: sqlite3.Connection, copy: int, size: int, offset: int, columns: str, source: tuple[int, ...]) -> None:
    marks = ",?" * len(source)
    for first, last in ((0, offset - 1), (offset + 1, size - 1)):
        if first <= last:
            conn.execute(
                f"insert into block (inode_id, first_byte, last_byte, {columns}) values (?,?,?{marks})",
                (copy, first, last, *source),
            )
    conn.execute("insert into block (inode_id, first_byte, last_byte, data) values (?,?,?,?)",
                 (copy, offset, offset, b"x"))  # fmt: skip


def read_byte_layers(conn: sqlite3.Connection, ino: int, offset: int) -> bytes:
    query = ("select first_byte, last_byte, data, source from block where inode_id = ? and first_byte <= ?"
             " order by first_byte desc limit 1")  # fmt: skip
    first, _, data, source = conn.execute(query, (ino, offset)).fetchone()
    if source is not None:
        first, _, data, _ = conn.execute(query, (source, offset)).fetchone()
    return data[offset - first : offset - first + 1]


# --- Approach 2: a base with references ------------------------------------------------------------

BASE_SCHEMA = (
    SCHEMA
    + """
alter table block add column package integer;  -- a reference: these bytes are that file's
alter table block add column source integer;
create table ref (parent integer, name text, package integer not null, inode integer not null,
                  primary key (parent, name)) without rowid;
create index ref_package on ref(package);
create table changed (package integer, inode integer, local integer not null,
                      primary key (package, inode)) without rowid;
"""
)


def new_base(path: Path) -> sqlite3.Connection:
    conn = connect(path, BASE_SCHEMA)
    add_inode(conn, 1, DIR)
    return conn


class Base:
    def __init__(self, root: Path, path: Path) -> None:
        self.root, self.path = root, path
        self.conn = new_base(path)
        self.packages: dict[int, sqlite3.Connection] = {}
        self.chain = [self.conn]  # the newest first

    def package(self, index: int) -> sqlite3.Connection:
        """Package n of the index is the file n - 1."""
        conn = self.packages.get(index)
        if conn is None:
            conn = self.packages[index] = open_package(self.root, index - 1)
        return conn

    def index(self, number: int, source: Path) -> None:
        """A package arrives: its directories are added to the index. No data is read."""
        pkg = sqlite3.connect(f"file:{source}?mode=ro", uri=True, isolation_level=None)
        self.merge(pkg, number, 1, 1)
        pkg.close()

    def merge(self, pkg: sqlite3.Connection, number: int, theirs: int, ours: int) -> None:
        conn = self.conn
        names = pkg.execute(
            "select l.name, l.child_id, i.mode from link l join inode i on i.id = l.child_id where l.parent_id = ?",
            (theirs,),
        ).fetchall()
        for name, child, mode in names:
            is_dir = mode & 0o170000 == 0o040000
            own = conn.execute("select child_id from link where parent_id = ? and name = ?", (ours, name)).fetchone()
            if own is not None:  # a shared directory of the base
                self.merge(pkg, number, child, own[0])
                continue
            other = conn.execute("select package, inode from ref where parent = ? and name = ?",
                                 (ours, name)).fetchone()  # fmt: skip
            if other is not None and is_dir:
                self.merge(pkg, number, child, self.split(ours, name, other))
            else:
                conn.execute("insert or replace into ref values (?,?,?,?)", (ours, name, number, child))

    def split(self, parent: int, name: str, other: tuple[int, int]) -> int:
        """A second package has this directory: it becomes a directory of the base, one reference per name."""
        number, theirs = other
        opened = number not in self.packages
        pkg = self.package(number)
        ours = add_inode(self.conn, None, DIR)
        add_link(self.conn, parent, name, ours)
        self.conn.execute("delete from ref where parent = ? and name = ?", (parent, name))
        self.conn.executemany(
            "insert into ref values (?,?,?,?)",
            [(ours, n, number, c) for n, c in pkg.execute("select name, child_id from link where parent_id = ?",
                                                           (theirs,))],  # fmt: skip
        )
        if opened:  # indexing keeps no package open
            self.packages.pop(number).close()
        return ours

    def resolve(self, path: str) -> tuple[int, int]:
        """(package, inode), or (0, inode) for a directory of the base. Each base of the chain is asked."""
        number, ino = 0, 1
        for part in path.split("/"):
            if number:
                ino = self.package(number).execute(
                    "select child_id from link where parent_id = ? and name = ?", (ino, part)
                ).fetchone()[0]
                continue
            for conn in self.chain:
                row = conn.execute(
                    "select 0, child_id from link where parent_id = ?1 and name = ?2"
                    " union all select package, inode from ref where parent = ?1 and name = ?2",
                    (ino, part),
                ).fetchone()
                if row is not None:
                    number, ino = row
                    break
        return number, ino

    def stat(self, number: int, ino: int) -> Any:
        if number:
            for conn in self.chain:
                row = conn.execute("select local from changed where package = ? and inode = ?",
                                   (number, ino)).fetchone()  # fmt: skip
                if row is not None:
                    return conn.execute("select * from inode where id = ?", row).fetchone()
            return self.package(number).execute("select * from inode where id = ?", (ino,)).fetchone()
        return self.conn.execute("select * from inode where id = ?", (ino,)).fetchone()

    def lookup(self, path: str) -> Any:
        return self.stat(*self.resolve(path))


class BaseView:
    """Approach 2 with the cache of approach 1: merged directories, kept in memory. The changed files of every
    base are read when it is mounted."""

    def __init__(self, base: Base) -> None:
        self.base = base
        self.dirs: dict[tuple[int, int], dict[str, tuple[int, int]]] = {}
        self.changed: dict[tuple[int, int], tuple[sqlite3.Connection, int]] = {}
        for conn in base.chain:  # the newest first
            for number, ino, local in conn.execute("select package, inode, local from changed"):
                self.changed.setdefault((number, ino), (conn, local))

    def listing(self, number: int, ino: int) -> dict[str, tuple[int, int]]:
        found = self.dirs.get((number, ino))
        if found is None:
            found = self.dirs[number, ino] = {}
            if number:
                for name, child in self.base.package(number).execute(
                    "select name, child_id from link where parent_id = ?", (ino,)
                ):
                    found[name] = (number, child)
            else:
                for conn in self.base.chain:
                    for name, child, package_number in conn.execute(
                        "select name, child_id, 0 from link where parent_id = ?1"
                        " union all select name, inode, package from ref where parent = ?1",
                        (ino,),
                    ):
                        found.setdefault(name, (package_number, child))
        return found

    def stat(self, number: int, ino: int) -> Any:
        conn, local = self.changed.get((number, ino), (None, ino))
        if conn is None:
            conn = self.base.package(number) if number else self.base.conn
        return conn.execute("select * from inode where id = ?", (local,)).fetchone()

    def lookup(self, path: str) -> Any:
        number, ino = 0, 1
        for part in path.split("/"):
            number, ino = self.listing(number, ino)[part]
        return self.stat(number, ino)


def copy_up_base(base: Base, number: int, ino: int, offset: int, conn: sqlite3.Connection | None = None) -> None:
    conn = conn or base.conn
    mode, size = base.package(number).execute("select mode, size from inode where id = ?", (ino,)).fetchone()
    copy = add_inode(conn, None, mode, size)
    conn.execute("insert into changed values (?,?,?)", (number, ino, copy))
    refer(conn, copy, size, offset, "package, source", (number, ino))


# --- Approach 3: a copy-on-write tree --------------------------------------------------------------

TREE_SCHEMA = """
create table node (id integer primary key, kind integer not null, refs integer not null default 0, hash blob,
                   number integer, mode integer, size integer, mtime integer, list integer);
-- The bytes are apart from the counts, so that a new count never writes the bytes again.
create table content (node integer primary key, data blob not null);
create unique index node_hash on node(hash) where hash is not null;
create table entry (node integer, name text, child integer not null, primary key (node, name)) without rowid;
create table root (id integer primary key, node integer not null);
"""
DATA, LIST, RECORD, DIRECTORY, INDEX, LEAF = range(6)
ITEM = struct.Struct("<qI")  # one line of a list: a node and its length
FAN = 256


class Tree:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.conn = connect(path, TREE_SCHEMA)
        self.numbers = 0
        self.unsplit: set[int] = set()  # the roots of the merges kept whole, to compare with

    def blob(self, kind: int, data: bytes, children: Iterable[int] = ()) -> int:
        """A node named by the hash of its bytes: equal content is stored once."""
        digest = hashlib.sha256(bytes([kind]) + data).digest()
        found = self.conn.execute("select id from node where hash = ?", (digest,)).fetchone()
        if found:
            return found[0]
        node = self.conn.execute("insert into node (kind, hash) values (?,?)", (kind, digest)).lastrowid
        self.conn.execute("insert into content values (?,?)", (node, data))
        self.use(children)
        return node

    def use(self, nodes: Iterable[int]) -> None:
        self.conn.executemany("update node set refs = refs + 1 where id = ?", [(node,) for node in nodes])

    def lists(self, items: list[tuple[int, int]]) -> int:
        """The list of a file's data, itself a tree when it is long."""
        if len(items) > FAN:
            items = [
                (self.lists(items[i : i + FAN]), sum(n for _, n in items[i : i + FAN]))
                for i in range(0, len(items), FAN)
            ]
        return self.blob(LIST, b"".join(ITEM.pack(*item) for item in items), [node for node, _ in items])

    def record(self, mode: int, data: Iterable[bytes]) -> int:
        items = [(self.blob(DATA, piece), len(piece)) for piece in data]
        listed = self.lists(items)
        self.numbers += 1
        node = self.conn.execute(
            "insert into node (kind, number, mode, size, mtime, list) values (?,?,?,?,?,?)",
            (RECORD, self.numbers, mode, sum(n for _, n in items), time.time_ns(), listed),
        ).lastrowid
        self.use([listed])
        return node

    def directory(self, names: dict[str, int], split: bool = False, kind: int = DIRECTORY) -> int:
        if split and len(names) > SPLIT:
            ordered = sorted(names)
            leaves = {ordered[i]: self.directory({n: names[n] for n in ordered[i : i + SPLIT]}, kind=LEAF)
                      for i in range(0, len(ordered), SPLIT)}  # fmt: skip
            return self.directory(leaves, kind=INDEX)
        self.numbers += 1
        node = self.conn.execute(
            "insert into node (kind, number, mode, size, mtime) values (?,?,?,0,?)",
            (kind, self.numbers, DIR, time.time_ns()),
        ).lastrowid
        self.conn.executemany("insert into entry values (?,?,?)", [(node, n, c) for n, c in names.items()])
        self.use(names.values())
        return node

    def load(self, source: Path) -> int:
        """A package is imported: every block is hashed, every name is written. Returns its root node."""
        pkg = sqlite3.connect(f"file:{source}?mode=ro", uri=True, isolation_level=None)

        def walk(ino: int) -> int:
            names = {}
            for name, child, mode in pkg.execute(
                "select l.name, l.child_id, i.mode from link l join inode i on i.id = l.child_id"
                " where l.parent_id = ?",
                (ino,),
            ).fetchall():
                if mode & 0o170000 == 0o040000:
                    names[name] = walk(child)
                else:
                    blocks = pkg.execute("select data from block where inode_id = ? order by first_byte", (child,))
                    names[name] = self.record(mode, (data for (data,) in blocks))
            return self.directory(names)

        node = walk(1)
        pkg.close()
        return node

    def add_root(self, node: int) -> int:
        self.use([node])
        return self.conn.execute("insert into root (node) values (?)", (node,)).lastrowid

    def entries(self, node: int) -> list[tuple[str, int, int]]:
        return self.conn.execute(
            "select e.name, e.child, n.kind from entry e join node n on n.id = e.child where e.node = ?", (node,)
        ).fetchall()

    def merge(self, nodes: list[int], split: bool) -> int:
        """The directory that these directory nodes make, the first on top. A name of one package is its node."""
        found: dict[str, list[tuple[int, int]]] = {}
        for node in nodes:
            for name, child, kind in self.entries(node):
                found.setdefault(name, []).append((child, kind))
        names = {}
        for name, children in found.items():
            if len(children) > 1 and children[0][1] == DIRECTORY:
                names[name] = self.merge([c for c, k in children if k == DIRECTORY], split)
            else:
                names[name] = children[0][0]
        return self.directory(names, split)

    def way(self, root: int, path: str) -> list[tuple[int, str]]:
        """The steps from the root node to a file: (node, name in it). The last child is the record."""
        steps, node = [], self.conn.execute("select node from root where id = ?", (root,)).fetchone()[0]
        for part in path.split("/"):
            if self.conn.execute("select kind from node where id = ?", (node,)).fetchone()[0] == INDEX:
                first, leaf = self.conn.execute(
                    "select name, child from entry where node = ? and name <= ? order by name desc limit 1",
                    (node, part),
                ).fetchone() or self.conn.execute(
                    "select name, child from entry where node = ? order by name limit 1", (node,)
                ).fetchone()
                steps.append((node, first))
                node = leaf
            steps.append((node, part))
            row = self.conn.execute("select child from entry where node = ? and name = ?", (node, part)).fetchone()
            node = row[0] if row else 0
        return steps

    def list(self, root: int, path: str) -> list[Any]:
        """The names of a directory, each with its attributes."""
        node, name = self.way(root, path)[-1]
        waiting = [self.conn.execute("select child from entry where node = ? and name = ?", (node, name)).fetchone()[0]]
        found = []
        while waiting:
            for name, child, kind in self.entries(waiting.pop()):
                if kind == LEAF:
                    waiting.append(child)
                else:
                    found.append(self.conn.execute("select number, mode, size, mtime from node where id = ?",
                                                   (child,)).fetchone())  # fmt: skip
        return found

    def lookup(self, root: int, path: str) -> Any:
        node, name = self.way(root, path)[-1]
        child = self.conn.execute("select child from entry where node = ? and name = ?", (node, name)).fetchone()[0]
        return self.conn.execute("select number, mode, size, mtime from node where id = ?", (child,)).fetchone()

    def release(self, node: int) -> None:
        """One user less. A node without users is removed, and its children are released."""
        waiting = [node]
        while waiting:
            node = waiting.pop()
            refs, kind, listed = self.conn.execute(
                "update node set refs = refs - 1 where id = ? returning refs, kind, list", (node,)
            ).fetchall()[0]
            if refs:
                continue
            if listed is not None:
                waiting.append(listed)
            if kind == LIST:
                waiting.extend(item[0] for item in ITEM.iter_unpack(self.data(node)))
            waiting.extend(c for (c,) in self.conn.execute("select child from entry where node = ?", (node,)))
            self.conn.execute("delete from entry where node = ?", (node,))
            self.conn.execute("delete from content where node = ?", (node,))
            self.conn.execute("delete from node where id = ?", (node,))

    def data(self, node: int) -> bytes:
        return self.conn.execute("select data from content where node = ?", (node,)).fetchone()[0]

    def own(self, node: int) -> int:
        """A copy of a directory or record node, with the same children."""
        conn = self.conn
        copy = conn.execute(
            "insert into node (kind, number, mode, size, mtime, list)"
            " select kind, number, mode, size, mtime, list from node where id = ?",
            (node,),
        ).lastrowid
        conn.execute("insert into entry select ?, name, child from entry where node = ?", (copy, node))
        conn.execute("update node set refs = refs + 1 where id in"
                     " (select child from entry where node = ?1 union all select list from node where id = ?1)",
                     (copy,))  # fmt: skip
        return copy

    def descend(self, root: int, path: str, never_in_place: bool) -> tuple[int, str]:
        """Makes the path to a name writable by this tree alone, and returns its last directory. A node that
        another tree uses is copied, and so is all below it. With `never_in_place`, every node is."""
        conn = self.conn
        steps = self.way(root, path)
        node = steps[0][0]
        shared = never_in_place or conn.execute("select refs from node where id = ?", (node,)).fetchone()[0] > 1
        if shared:
            copy = self.own(node)
            conn.execute("update root set node = ? where id = ?", (copy, root))
            self.use([copy])
            self.release(node)
            node = copy
        for (_, name), (child, _) in zip(steps, steps[1:]):
            child = conn.execute("select child from entry where node = ? and name = ?", (node, name)).fetchone()[0]
            shared = shared or conn.execute("select refs from node where id = ?", (child,)).fetchone()[0] > 1
            if shared:
                child = self.replace(node, name, self.own(child))
            node = child
        return node, steps[-1][1]

    def replace(self, directory: int, name: str, child: int) -> int:
        old = self.conn.execute("select child from entry where node = ? and name = ?", (directory, name)).fetchone()
        self.conn.execute("insert or replace into entry values (?,?,?)", (directory, name, child))
        self.use([child])
        if old:
            self.release(old[0])
        return child

    def refs(self, node: int) -> int:
        return self.conn.execute("select refs from node where id = ?", (node,)).fetchone()[0]

    def write_where_it_lies(self, listed: int, offset: int) -> bool:
        """Writes a byte into its data node, when no one else uses the node or a list above it."""
        if self.refs(listed) > 1:
            return False
        for node, length in ITEM.iter_unpack(self.data(listed)):
            if offset < length:
                if self.conn.execute("select kind from node where id = ?", (node,)).fetchone()[0] == LIST:
                    return self.write_where_it_lies(node, offset)
                if self.refs(node) > 1:
                    return False
                with self.conn.blobopen("content", "data", node) as blob:
                    blob[offset] = blob[offset] ^ 1
                self.conn.execute("update node set hash = null where id = ? and hash is not null", (node,))
                return True
            offset -= length
        return False

    def graft(self, directory: int, package_node: int) -> None:
        """A package arrives on a merged stack: its names are added to the stack's own directories."""
        for name, child, kind in self.entries(package_node):
            holder = directory
            if self.conn.execute("select kind from node where id = ?", (holder,)).fetchone()[0] == INDEX:
                key, leaf = self.conn.execute(
                    "select name, child from entry where node = ? and name <= ? order by name desc limit 1",
                    (directory, name),
                ).fetchone() or self.conn.execute(
                    "select name, child from entry where node = ? order by name limit 1", (directory,)
                ).fetchone()
                holder = self.replace(directory, key, self.own(leaf)) if self.refs(leaf) > 1 else leaf
            old = self.conn.execute(
                "select e.child, n.kind from entry e join node n on n.id = e.child where e.node = ? and e.name = ?",
                (holder, name),
            ).fetchone()
            if old and kind == DIRECTORY and old[1] in (DIRECTORY, INDEX):
                target = self.replace(holder, name, self.own(old[0])) if self.refs(old[0]) > 1 else old[0]
                self.graft(target, child)
            else:
                self.replace(holder, name, child)

    def change(self, root: int, path: str, offset: int, never_in_place: bool = False,
               data_in_place: bool = False) -> None:  # fmt: skip
        """One byte of a file changes. Its block is written again whole, as are the lists above it, unless
        `data_in_place` and no one else uses the block."""
        conn = self.conn
        directory, name = self.descend(root, path, never_in_place)
        record, refs = conn.execute(
            "select n.id, n.refs from entry e join node n on n.id = e.child where e.node = ? and e.name = ?",
            (directory, name),
        ).fetchone()
        if never_in_place or refs > 1:
            record = self.replace(directory, name, self.own(record))
        listed = conn.execute("select list from node where id = ?", (record,)).fetchone()[0]
        if data_in_place and self.write_where_it_lies(listed, offset):
            conn.execute("update node set mtime = ? where id = ?", (time.time_ns(), record))
            return
        new = self.rewrite(listed, offset)
        conn.execute("update node set list = ?, mtime = ? where id = ?", (new, time.time_ns(), record))
        self.use([new])
        self.release(listed)

    def rewrite(self, listed: int, offset: int) -> int:
        items = list(ITEM.iter_unpack(self.data(listed)))
        for index, (node, length) in enumerate(items):
            if offset < length:
                if self.conn.execute("select kind from node where id = ?", (node,)).fetchone()[0] == LIST:
                    items[index] = (self.rewrite(node, offset), length)
                else:
                    piece = bytearray(self.data(node))
                    piece[offset] ^= 1
                    items[index] = (self.blob(DATA, bytes(piece)), length)
                break
            offset -= length
        return self.blob(LIST, b"".join(ITEM.pack(*item) for item in items), [node for node, _ in items])

    def create(self, root: int, path: str) -> None:
        directory, name = self.descend(root, path, False)
        self.replace(directory, name, self.record(FILE, [b"new"]))


# --- The runs --------------------------------------------------------------------------------------


def note(out: dict[str, Any], section: str, **values: Any) -> None:
    out.setdefault(section, {}).update(values)
    print(json.dumps({section: values}), flush=True)


def tool_names(count: int, sample: int) -> list[str]:
    picked = random.Random(count).sample(range(2 * count), min(sample, 2 * count))
    return [f"usr/bin/tool-{n // 2:05}-{n % 2}" for n in picked]


def resident_kib() -> int:
    return int(re.search(r"VmRSS:\s+(\d+)", Path("/proc/self/status").read_text())[1])


def memory_connections(root: Path, count: int, immutable: bool) -> None:
    """In a process of its own: one connection per package, each after one lookup."""
    before, fds = resident_kib(), len(os.listdir("/proc/self/fd"))
    open_connections, start = [], time.perf_counter()
    for index in range(count):
        conn = open_package(root, index, immutable)
        conn.execute("select child_id from link where parent_id = 1 and name = 'usr'").fetchone()
        open_connections.append(conn)
    print(json.dumps({"connections": count, "ms": round((time.perf_counter() - start) * 1000),
                      "mib": round((resident_kib() - before) / 1024),
                      "files": len(os.listdir("/proc/self/fd")) - fds}))  # fmt: skip


def memory_view(path: Path) -> None:
    """In a process of its own: one connection, and the merged view of usr/bin."""
    before = resident_kib()
    conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True, isolation_level=None)
    view = View(conn, 1)
    view.listing(view.listing(view.listing(view.root)["usr"])["bin"])
    print(json.dumps({"mib": round((resident_kib() - before) / 1024)}))


def child(*arguments: Any) -> dict[str, Any]:
    done = subprocess.run([sys.executable, __file__, *map(str, arguments)], check=True, capture_output=True, text=True)
    return json.loads(done.stdout)


def today(root: Path, out: dict[str, Any]) -> None:
    """The present format, to compare with: a directory of 20, of 1,000 and of 20,000 names."""
    for names in (20, 1000, 20000):
        path = root / f"today-{names}.flocon"
        write_image(path, ((f"usr/bin/f{n:05}", bytes(3000)) for n in range(names)))
        conn = connect(path)
        directory = conn.execute("select child_id from link where name = 'bin'").fetchone()[0]
        ino = conn.execute("select child_id from link where parent_id = ? and name = 'f00007'", (directory,)).fetchone()[0]
        block = conn.execute("select id from block where inode_id = ?", (ino,)).fetchone()[0]

        def overwrite() -> None:
            with conn.blobopen("block", "data", block) as blob:
                blob[0] = 1
            conn.execute("update inode set mtime = ?, ctime = ? where id = ?", (time.time_ns(),) * 2 + (ino,))

        def create() -> None:
            new = add_inode(conn, None, FILE, 3)
            add_link(conn, directory, "new", new)
            add_blocks(conn, new, b"new")

        note(out, f"today, {names} names", overwrite=measured(conn, path, overwrite),
             create=measured(conn, path, create))  # fmt: skip

        def lookup(name: str) -> Any:
            parent = 1
            for part in ("usr", "bin", name):
                parent = conn.execute("select child_id from link where parent_id = ? and name = ?",
                                      (parent, part)).fetchone()[0]  # fmt: skip
            return conn.execute("select * from inode where id = ?", (parent,)).fetchone()

        sample = [f"f{n:05}" for n in random.Random(names).sample(range(names), min(200, names))]
        per_item_us(sample, lookup)
        note(out, f"today, {names} names", lookup_us=per_item_us(sample, lookup), list_with_attributes_ms=round(timed(
            lambda: [conn.execute("select * from inode where id = ?", (child,)).fetchone() for (child,) in
                     conn.execute("select child_id from link where parent_id = ?", (directory,)).fetchall()]), 1))
        conn.close()


def stacks(root: Path, counts: list[int], out: dict[str, Any]) -> tuple[Layers, Base, Tree, list[int]]:
    layers, base, tree = Layers(root / "layers.db"), Base(root, root / "base.db"), Tree(root / "tree.db")
    roots: list[int] = []
    done, spent = 0, [0.0, 0.0, 0.0]
    for count in counts:
        added = range(done, count)

        # Layer 0 and package 0 are not used: package n of a stack is the file n - 1.
        def import_layers() -> None:
            for n in added:
                layers.arrive(n + 1, package(root, n), committed)
                if n % 500 == 499:
                    checkpoint(layers.conn)

        def index_all() -> None:
            for n in added:
                committed(base.conn, base.path, lambda: base.index(n + 1, package(root, n)))
                if n % 500 == 499:
                    checkpoint(base.conn)

        def load_all() -> None:
            def load(n: int) -> None:
                roots.append(tree.load(package(root, n)))
                tree.add_root(roots[-1])

            for n in added:
                committed(tree.conn, tree.path, lambda: load(n))
                if n % 500 == 499:
                    checkpoint(tree.conn)

        spent[0] += timed(import_layers)
        spent[1] += timed(index_all)
        spent[2] += timed(load_all)
        done = count
        for conn in (layers.conn, base.conn, tree.conn):
            checkpoint(conn)
        note(out, f"{count} packages", import_layers_s=round(spent[0] / 1000, 1), index_base_s=round(spent[1] / 1000, 1),
             import_tree_s=round(spent[2] / 1000, 1),
             layers_mib=round(layers.path.stat().st_size / MIB), base_mib=round(base.path.stat().st_size / MIB, 2),
             tree_mib=round(tree.path.stat().st_size / MIB),
             index_rows=base.conn.execute("select count(*) from ref").fetchone()[0],
             packages_mib=round(sum(package(root, n).stat().st_size for n in range(count)) / MIB))  # fmt: skip
        measure_stack(root, count, out, layers, base, tree, roots)
    return layers, base, tree, roots


def measure_stack(root: Path, count: int, out: dict[str, Any], layers: Layers, base: Base, tree: Tree,
                  roots: list[int]) -> None:  # fmt: skip
    section = f"{count} packages"
    names = tool_names(count, 200)
    top = 20000  # a writable layer above the packages

    layers.conn.execute("begin")
    stack = layers.conn.execute("insert into stack default values").lastrowid
    layers.conn.execute("insert into stack_layer select ?, pos, layer from stack_layer where stack = 1", (stack,))
    layers.add_layer(top, stack, frozen=False)
    add_inode(layers.conn, (top << LAYER) + 1, DIR)
    layers.conn.execute("commit")
    view = View(layers.conn, stack)
    note(out, section, layers_first_lookup_ms=round(timed(lambda: view.lookup(names[0])), 1),
         layers_lookup_us=per_item_us(names, view.lookup), layers_again_us=per_item_us(names, view.lookup),
         layers_view=child("--memory-view", layers.path))  # fmt: skip
    def list_layers(mounted: View) -> None:
        merged_bin = mounted.listing(mounted.listing(mounted.listing(mounted.root)["usr"])["bin"])
        for ids in merged_bin.values():
            layers.conn.execute("select * from inode where id = ?", (mounted.newest(ids[0]),)).fetchone()

    fresh = View(layers.conn, stack)
    note(out, section, layers_first_list_ms=round(timed(lambda: list_layers(fresh))),
         layers_list_again_ms=round(timed(lambda: list_layers(fresh))))  # fmt: skip

    for conn in base.packages.values():
        conn.close()
    base.packages.clear()
    note(out, section, base_first_lookup_ms=round(timed(lambda: base.lookup(names[0])), 2),
         base_lookup_us=per_item_us(names, base.lookup), base_again_us=per_item_us(names, base.lookup))  # fmt: skip
    bin_dir = base.resolve("usr/bin")[1]
    listed = base.conn.execute("select package, inode from ref where parent = ?", (bin_dir,)).fetchall()
    for conn in base.packages.values():
        conn.close()
    base.packages.clear()
    note(out, section, base_list_with_attributes_ms=round(timed(lambda: [base.stat(*row) for row in listed])),
         base_open_after_list=len(base.packages))  # fmt: skip
    note(out, section, base_list_again_ms=round(timed(lambda: [base.stat(*row) for row in listed])))
    for conn in base.packages.values():
        conn.close()
    base.packages.clear()
    cached = BaseView(base)
    note(out, section, base_cached_first_lookup_ms=round(timed(lambda: cached.lookup(names[0])), 2),
         base_cached_lookup_us=per_item_us(names, cached.lookup),
         base_cached_again_us=per_item_us(names, cached.lookup))  # fmt: skip
    for conn in base.packages.values():
        conn.close()
    base.packages.clear()
    note(out, section, connections=child("--memory", root, count), immutable=child("--memory", root, count, "--immutable"))

    views: dict[bool, int] = {}
    for split in (False, True):

        def merge() -> None:
            views[split] = tree.add_root(tree.merge(list(reversed(roots)), split))

        note(out, section, **{f"tree_{'split' if split else 'whole'}_merge": measured(tree.conn, tree.path, merge)})
        if not split:
            tree.unsplit.add(views[split])
    note(out, section, tree_lookup_us=per_item_us(names, lambda n: tree.lookup(views[False], n)),
         tree_split_lookup_us=per_item_us(names, lambda n: tree.lookup(views[True], n)))  # fmt: skip

    for split, view_id in views.items():
        note(out, section, **{f"tree_{'split' if split else 'whole'}_list_with_attributes_ms":
                              round(timed(lambda: tree.list(view_id, "usr/bin")))})

    # Approach 3: a change in the merged usr/bin, before and after a clone, and in a package's own directory.
    own = f"usr/share/pkgs/{count // 2:05}/f000"
    for split, view_id in views.items():
        tag = "split" if split else "whole"
        twin = []

        def clone() -> None:
            twin.append(tree.add_root(tree.conn.execute("select node from root where id = ?", (view_id,)).fetchone()[0]))

        note(out, section, **{
            f"tree_{tag}_clone": measured(tree.conn, tree.path, clone),
            f"tree_{tag}_first_change_after_clone": measured(tree.conn, tree.path, lambda: tree.change(twin[0], names[1], 0)),
            f"tree_{tag}_same_file_again": measured(tree.conn, tree.path, lambda: tree.change(twin[0], names[1], 1)),
            f"tree_{tag}_other_file": measured(tree.conn, tree.path, lambda: tree.change(twin[0], names[2], 0)),
            f"tree_{tag}_create_in_bin": measured(tree.conn, tree.path, lambda: tree.create(twin[0], "usr/bin/new")),
            f"tree_{tag}_create_second": measured(tree.conn, tree.path, lambda: tree.create(twin[0], "usr/bin/newer")),
            f"tree_{tag}_same_file_where_it_lies": measured(
                tree.conn, tree.path, lambda: tree.change(twin[0], names[1], 2, data_in_place=True)),
            f"tree_{tag}_file_under_pkgs": measured(tree.conn, tree.path, lambda: tree.change(twin[0], own, 0)),
            f"tree_{tag}_never_in_place": measured(tree.conn, tree.path,
                                                    lambda: tree.change(twin[0], names[3], 0, never_in_place=True)),
            f"tree_{tag}_same_file_never_in_place": measured(
                tree.conn, tree.path, lambda: tree.change(twin[0], names[3], 1, never_in_place=True)),
        })  # fmt: skip

        def hundred() -> None:
            for name in names[10:110]:
                tree.change(twin[0], name, 2)

        note(out, section, **{f"tree_{tag}_100_changes_one_commit": measured(tree.conn, tree.path, hundred)})

        def drop() -> None:
            tree.conn.execute("delete from root where id = ?", (twin[0],))

        node = tree.conn.execute("select node from root where id = ?", (twin[0],)).fetchone()[0]
        note(out, section, **{f"tree_{tag}_delete": measured(tree.conn, tree.path, drop),
                              f"tree_{tag}_delete_background": measured(tree.conn, tree.path, lambda: tree.release(node))})

    # Clones of approaches 1 and 2.
    def clone_layers() -> None:
        for side in (top + 1, top + 2):
            other = layers.conn.execute("insert into stack default values").lastrowid
            layers.conn.execute("insert into stack_layer select ?, pos, layer from stack_layer where stack = ?",
                                (other, stack))  # fmt: skip
            layers.add_layer(side, other, frozen=False)
            add_inode(layers.conn, (side << LAYER) + 1, DIR)
        layers.conn.execute("update layer set frozen = 1 where id = ?", (top,))

    note(out, section, layers_clone=measured(layers.conn, layers.path, clone_layers))
    paths = [root / f"clone-{count}-{side}.db" for side in range(2)]
    note(out, section, base_clone_ms=round(timed(lambda: [new_base(path).close() for path in paths]), 1))

    # One more package, and a new version of one package with one file changed.
    new = root / "new.flocon"
    old = package(root, count // 2)
    changed = f"usr/share/pkgs/{count // 2:05}/f000"
    write_image(new, package_files(count // 2, changed))
    checkpoint(layers.conn)
    number = 21000
    note(out, section, layers_update=layers.arrive(number, new))

    def reindex() -> None:
        # The rows of the old version go, those of the new one come. A name that another package also has is
        # not looked for again: see the page.
        base.conn.execute("delete from ref where package = ?", (count // 2 + 1,))
        base.index(number, new)

    note(out, section, base_update=measured(base.conn, base.path, reindex))
    newer: list[int] = []
    note(out, section, tree_update=measured(tree.conn, tree.path, lambda: newer.append(tree.load(new))),
         package_kib=round(old.stat().st_size / 1024))  # fmt: skip
    stack_node = tree.conn.execute("select node from root where id = ?", (views[True],)).fetchone()[0]
    note(out, section, tree_graft=measured(tree.conn, tree.path, lambda: tree.graft(stack_node, newer[0])))
    new.unlink()
    committed(base.conn, base.path, lambda: (base.conn.execute("delete from ref where package = ?", (number,)),
                                             base.index(count // 2 + 1, old)))  # fmt: skip
    # The trial layers and packages are taken out again, so that the next count starts clean.
    layers.conn.execute("begin")
    layers.conn.execute("delete from stack_layer where stack > 1 or layer >= 20000")
    layers.conn.execute("delete from stack where id > 1")
    layers.conn.execute("delete from inode where id >= ?", (20000 << LAYER,))
    layers.conn.execute("delete from layer where id >= 20000")
    layers.conn.execute("commit")


def changes(root: Path, count: int, out: dict[str, Any], layers: Layers, base: Base, tree: Tree,
            roots: list[int]) -> None:  # fmt: skip
    """The largest stack: copy-ups, a fork with 32 MiB of its own and its deletion, and long chains."""
    names = [f"usr/bin/tool-{n // 2:05}-{n % 2}" for n in range(min(1000, 2 * count))]
    first, second = 22000, 23000
    conn = layers.conn
    conn.execute("begin")
    stack = conn.execute("insert into stack default values").lastrowid
    conn.execute("insert into stack_layer select ?, pos, layer from stack_layer where stack = 1", (stack,))
    layers.add_layer(first, stack, frozen=False)
    add_inode(conn, (first << LAYER) + 1, DIR)
    conn.execute("commit")
    view = View(conn, stack)
    files = [view.lookup(name) for name in names]

    one = measured(conn, layers.path, lambda: copy_up_layers(layers, first, files[0][0], 0))

    def all_layers() -> None:
        for row in files[1:]:
            copy_up_layers(layers, first, row[0], 0)

    note(out, "copy-up", layers_one=one, layers_rest=measured(conn, layers.path, all_layers), files=len(files))

    def again(target: sqlite3.Connection, copy: int) -> None:
        block = target.execute("select id from block where inode_id = ? and first_byte = 0", (copy,)).fetchone()[0]
        with target.blobopen("block", "data", block) as blob:
            blob[0] = 2
        target.execute("update inode set mtime = ?, ctime = ? where id = ?", (time.time_ns(),) * 2 + (copy,))

    # The top has no usr/bin yet: the first new file there copies the two directories.
    made = [(first << LAYER) + 100000 + n for n in range(4)]

    def create_first() -> None:
        for parent, ino, name in ((1, made[0], "usr"), (made[0], made[1], "bin")):
            add_inode(conn, ino, DIR)
            add_link(conn, (first << LAYER) + 1 if name == "usr" else parent, name, ino)
        add_inode(conn, made[2], FILE, 3)
        add_link(conn, made[1], "new", made[2])
        add_blocks(conn, made[2], b"new")

    def create_second() -> None:
        add_inode(conn, made[3], FILE, 3)
        add_link(conn, made[1], "newer", made[3])
        add_blocks(conn, made[3], b"new")

    note(out, "ordinary", layers_same_file_again=measured(
             conn, layers.path, lambda: again(conn, view.newest(files[0][0]))),
         layers_first_create_in_bin=measured(conn, layers.path, create_first),
         layers_second_create_in_bin=measured(conn, layers.path, create_second))  # fmt: skip

    def fill_layers() -> None:
        for row in files:
            copy = view.newest(row[0])
            conn.execute("delete from block where inode_id = ?", (copy,))
            add_blocks(conn, copy, os.urandom(row[4]))

    written = round(sum(row[4] for row in files) / MIB, 1)
    measured(conn, layers.path, fill_layers)

    def mark() -> None:
        conn.execute("update stack set deleted = 1 where id = ?", (stack,))

    def erase() -> None:
        conn.execute("delete from inode where id between ? and ?", (first << LAYER, ((first + 1) << LAYER) - 1))

    note(out, "delete", fork_mib=written, layers_delete=measured(conn, layers.path, mark),
         layers_background=measured(conn, layers.path, erase))  # fmt: skip

    b = base.conn
    resolved = [base.resolve(name) for name in names]
    one = measured(b, base.path, lambda: copy_up_base(base, *resolved[0], 0))

    def all_base() -> None:
        for number, ino in resolved[1:]:
            copy_up_base(base, number, ino, 0)

    note(out, "copy-up", base_one=one, base_rest=measured(b, base.path, all_base))
    copy = b.execute("select local from changed where package = ? and inode = ?", resolved[0]).fetchone()[0]
    bin_dir = base.resolve("usr/bin")[1]

    def create_in_base() -> None:
        new = add_inode(b, None, FILE, 3)
        add_link(b, bin_dir, "new", new)
        add_blocks(b, new, b"new")

    note(out, "ordinary", base_same_file_again=measured(b, base.path, lambda: again(b, copy)),
         base_create_in_bin=measured(b, base.path, create_in_base))  # fmt: skip

    twin = root / "fork.db"
    fork = new_base(twin)
    fork.execute("begin")
    for row in files:
        add_blocks(fork, add_inode(fork, None, FILE, row[4]), os.urandom(row[4]))
    fork.execute("commit")
    checkpoint(fork)
    fork.close()
    note(out, "delete", base_delete_ms=round(timed(lambda: twin.rename(root / "trash.db")), 3),
         base_background_ms=round(timed((root / "trash.db").unlink), 1))  # fmt: skip

    t = tree.conn
    t.execute("begin")
    view_id = tree.add_root(tree.merge(list(reversed(roots)), True))
    forked = tree.add_root(t.execute("select node from root where id = ?", (view_id,)).fetchone()[0])
    t.execute("commit")

    def all_tree() -> None:
        for name in names:
            tree.change(forked, name, 0)

    note(out, "copy-up", tree_all=measured(t, tree.path, all_tree))
    node = t.execute("select node from root where id = ?", (forked,)).fetchone()[0]
    note(out, "delete", tree_delete=measured(t, tree.path, lambda: t.execute("delete from root where id = ?", (forked,))),
         tree_background=measured(t, tree.path, lambda: tree.release(node)))  # fmt: skip

    chains(root, out, layers, base, tool_names(count, 200), second)


def chains(root: Path, out: dict[str, Any], layers: Layers, base: Base, names: list[str], first: int) -> None:
    """Lookups after 1, 10 and 100 clones: each adds a layer or a base."""
    conn = layers.conn
    conn.execute("begin")
    stack = conn.execute("insert into stack default values").lastrowid
    conn.execute("insert into stack_layer select ?, pos, layer from stack_layer where stack = 1", (stack,))
    conn.execute("commit")
    origin = View(conn, stack).lookup(names[0])[0]
    base.chain = [base.conn]
    number, ino = base.resolve(names[0])
    done = 0
    for clones in (1, 10, 100):
        for n in range(done, clones):
            # Each snapshot holds a newer copy of one file: the worst case of the search for the highest.
            conn.execute("begin")
            layers.add_layer(first + n, stack)
            add_inode(conn, ((first + n) << LAYER) + 1, DIR)
            copy_up_layers(layers, first + n, origin, 0)
            conn.execute("commit")
            newer = new_base(root / f"chain-{n}.db")
            newer.execute("begin")
            copy_up_base(base, number, ino, 0, newer)
            newer.execute("commit")
            base.chain.insert(0, newer)
        done = clones
        view = View(conn, stack)
        view.lookup(names[0])
        for name in names:
            view.lookup(name)
            base.lookup(name)
        cached = BaseView(base)
        for name in names:
            cached.lookup(name)
        note(out, f"after {clones} clones", layers_first_ms=round(timed(lambda: View(conn, stack).lookup(names[0])), 1),
             layers_us=per_item_us(names, view.lookup), layers_file_changed_in_each_us=per_item_us([names[0]] * 200,
             view.lookup), base_us=per_item_us(names, base.lookup),
             base_file_changed_in_each_us=per_item_us([names[0]] * 200, base.lookup),
             base_cached_first_ms=round(timed(lambda: BaseView(base).lookup(names[0])), 1),
             base_cached_us=per_item_us(names, cached.lookup),
             base_cached_file_changed_in_each_us=per_item_us([names[0]] * 200, cached.lookup))  # fmt: skip


def split(root: Path, out: dict[str, Any]) -> None:
    """Approach 2: a second package writes into a directory that one package had, of 1,000 and 10,000 names."""
    for names in (1000, 10000):
        one, two = root / f"split-{names}-a.flocon", root / f"split-{names}-b.flocon"
        write_image(one, ((f"usr/share/many/f{n:05}", b"") for n in range(names)))
        write_image(two, [("usr/share/many/other", b"")])
        base = Base(root, root / f"split-{names}.db")
        committed(base.conn, base.path, lambda: base.index(1, one))
        base.packages[1] = sqlite3.connect(f"file:{one}?mode=ro", uri=True, isolation_level=None)
        note(out, f"split of {names} names", base_arrive=measured(base.conn, base.path, lambda: base.index(2, two)))


def big(root: Path, mib: int, out: dict[str, Any]) -> None:
    """One byte at the end of a large file."""
    source = root / "big.flocon"
    size = mib * MIB
    write_big_image(source, mib)
    offset = size - 1

    conn = connect(source)
    ino = 2
    block = conn.execute("select id, first_byte from block where inode_id = ? order by first_byte desc limit 1",
                         (ino,)).fetchone()  # fmt: skip

    def overwrite() -> None:
        with conn.blobopen("block", "data", block[0]) as blob:
            blob[offset - block[1]] = 1
        conn.execute("update inode set mtime = ?, ctime = ? where id = ?", (time.time_ns(),) * 2 + (ino,))

    note(out, "big file", mib=mib, today=measured(conn, source, overwrite))
    checkpoint(conn)
    conn.close()

    layers = Layers(root / "big-layers.db")
    note(out, "big file", layers_arrive=layers.arrive(1, source))
    layers.conn.execute("begin")
    layers.add_layer(2, frozen=False)
    layers.conn.execute("commit")
    lower = (1 << LAYER) + ino
    note(out, "big file", layers=measured(layers.conn, layers.path, lambda: copy_up_layers(layers, 2, lower, offset)))
    view = View(layers.conn, 1)
    assert read_byte_layers(layers.conn, view.newest(lower), offset) == b"x"
    assert read_byte_layers(layers.conn, view.newest(lower), 0) == read_byte_layers(layers.conn, lower, 0)

    base = Base(root, root / "big-base.db")
    base.packages[1] = sqlite3.connect(f"file:{source}?mode=ro", uri=True, isolation_level=None)
    note(out, "big file", base_arrive=measured(base.conn, base.path, lambda: base.index(1, source)),
         base=measured(base.conn, base.path, lambda: copy_up_base(base, 1, ino, offset)))  # fmt: skip

    tree = Tree(root / "big-tree.db")
    loaded = []
    note(out, "big file", tree_arrive=measured(tree.conn, tree.path, lambda: loaded.append(tree.load(source))))
    tree.conn.execute("begin")
    first = tree.add_root(loaded[0])
    second = tree.add_root(loaded[0])
    tree.conn.execute("commit")
    note(out, "big file", tree=measured(tree.conn, tree.path, lambda: tree.change(second, "big.bin", offset)))
    assert tree.lookup(first, "big.bin")[0] == tree.lookup(second, "big.bin")[0]
    data = os.urandom(64 * MIB)
    note(out, "big file", sha256_ms_per_mib=round(timed(lambda: hashlib.sha256(data).digest()) / 64, 2))


def write_big_image(path: Path, mib: int) -> None:
    """A file of `mib` MiB in blocks of 1 MiB, without holding it in memory."""
    conn = connect(path, SCHEMA)
    conn.execute("pragma synchronous=off")
    conn.execute("begin")
    add_inode(conn, 1, DIR)
    ino = add_inode(conn, None, FILE, mib * MIB)
    add_link(conn, 1, "big.bin", ino)
    for n in range(mib):
        conn.execute("insert into block (inode_id, first_byte, last_byte, data) values (?,?,?,?)",
                     (ino, n * MIB, (n + 1) * MIB - 1, os.urandom(MIB)))  # fmt: skip
    conn.execute("commit")
    conn.close()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dir", type=Path, help="an empty or missing directory: everything is written there")
    parser.add_argument("--packages", default="100,1000")
    parser.add_argument("--big-mib", type=int, default=64)
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--memory", nargs=2, help=argparse.SUPPRESS)
    parser.add_argument("--immutable", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--memory-view", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.memory:
        return memory_connections(Path(args.memory[0]), int(args.memory[1]), args.immutable)
    if args.memory_view:
        return memory_view(args.memory_view)
    if args.dir is None or (args.dir.exists() and any(args.dir.iterdir())):
        parser.error("--dir must be an empty or missing directory")
    root = args.dir
    root.mkdir(parents=True, exist_ok=True)
    counts = [int(n) for n in args.packages.split(",")]
    out: dict[str, Any] = {}
    note(out, "machine", sqlite=sqlite3.sqlite_version, python=sys.version.split()[0], cpus=os.cpu_count(),
         load=os.getloadavg()[0], script=hashlib.sha256(Path(__file__).read_bytes()).hexdigest()[:12])
    for index in range(max(counts)):
        package(root, index).parent.mkdir(parents=True, exist_ok=True)
        write_image(package(root, index), package_files(index))
    today(root, out)
    layers, base, tree, roots = stacks(root, counts, out)
    changes(root, counts[-1], out, layers, base, tree, roots)
    def erase_layers() -> None:
        for layer in range(1, counts[-1] + 1):
            committed(layers.conn, layers.path, lambda: layers.conn.execute(
                "delete from inode where id between ? and ?", (layer << LAYER, ((layer + 1) << LAYER) - 1)))
            if layer % 100 == 0:
                checkpoint(layers.conn)

    def erase_tree(roots_to_erase: list[tuple[int, int]]) -> None:
        for number, node in roots_to_erase:
            committed(tree.conn, tree.path, lambda: (tree.conn.execute("delete from root where id = ?", (number,)),
                                                     tree.release(node)))  # fmt: skip
            if number % 100 == 0:
                checkpoint(tree.conn)

    unsplit = [row for row in tree.conn.execute("select id, node from root").fetchall() if row[0] in tree.unsplit]
    erase_tree(unsplit)
    rest = tree.conn.execute("select id, node from root").fetchall()
    note(out, "delete", everything_mib=out[f"{counts[-1]} packages"]["packages_mib"],
         layers_everything_s=round(timed(erase_layers) / 1000, 1),
         tree_everything_s=round(timed(lambda: erase_tree(rest)) / 1000, 1))  # fmt: skip
    split(root, out)
    whole = root / "unlink-me"
    checkpoint(layers.conn)
    layers.conn.close()
    with whole.open("wb") as handle:
        for _ in range(out[f"{counts[-1]} packages"]["layers_mib"]):
            handle.write(os.urandom(MIB))
        handle.flush()
        os.fsync(handle.fileno())
    note(out, "delete", unlink_store_mib=round(whole.stat().st_size / MIB), unlink_store_ms=round(timed(whole.unlink)))
    big(root, args.big_mib, out)
    note(out, "machine", load_at_end=os.getloadavg()[0])
    print(json.dumps(out, indent=1))
    if not args.keep:  # only what this script wrote, by name, in a directory that it found empty
        for pattern in ("packages/*/*.flocon*", "*.flocon*", "*.db*", "unlink-me"):
            for written in root.glob(pattern):
                written.unlink()
        for directory in [*root.glob("packages/*"), root / "packages", root]:
            directory.rmdir()


if __name__ == "__main__":
    main()
