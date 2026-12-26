"""Source tree: untar a slice of Linux, git, grep, compile Lua, rm -rf."""

from __future__ import annotations

import hashlib
import subprocess
import tarfile
from pathlib import Path

from ..context import Context

SOURCES = Path("/srv/src")


def run(ctx: Context) -> None:
    archive = SOURCES / ctx.pick("linux-small.tar.zst", "linux-full.tar.zst", "linux-full.tar.zst")
    tree = ctx.root / "linux"
    expected = archive_digests(archive)
    ctx.note(f"{len(expected)} files in the tree")

    with ctx.timed("untar", flush=True):
        ctx.run(["tar", "--zstd", "-xf", archive, "-C", ctx.root])
    ctx.drop_caches()
    with ctx.timed("grep_cold"):
        first = ctx.run(["grep", "-rlE", "EXPORT_SYMBOL(_GPL)?\\(", tree])
    with ctx.timed("grep_warm"):
        second = ctx.run(["grep", "-rlE", "EXPORT_SYMBOL(_GPL)?\\(", tree])
    ctx.check(sorted(first.split()) == sorted(second.split()), "cold and warm grep agree")

    git = ["git", "-c", "safe.directory=*", "-c", "user.name=b", "-c", "user.email=b@localhost",
           "-c", "gc.auto=0", "-c", "maintenance.auto=false", "-C", str(tree)]  # fmt: skip
    with ctx.timed("git_add_commit", flush=True):
        ctx.run([*git, "init", "-q"])
        ctx.run([*git, "add", "-A"])
        ctx.run([*git, "commit", "-q", "-m", "import"])
    ctx.drop_caches()
    with ctx.timed("git_status_cold"):
        status = ctx.run([*git, "status", "--porcelain"])
    with ctx.timed("git_status_warm"):
        status += ctx.run([*git, "status", "--porcelain"])
    ctx.check(status == "", "git sees no change", status[:400])
    ctx.run([*git, "fsck", "--full", "--strict"])
    ctx.check(True, "git fsck is clean")

    ctx.run(["tar", "--zstd", "-xf", SOURCES / "lua.tar.zst", "-C", ctx.root])
    lua = ctx.root / "lua"
    with ctx.timed("compile_lua", flush=True):
        ctx.run(["make", "-C", lua / "src", "-j4", "MYCFLAGS=-O1", "linux"])
    answer = ctx.run([lua / "src/lua", "-e", "local s=0 for i=1,1000 do s=s+i end print(s)"])
    ctx.check(answer.strip() == "500500", "the compiled Lua works", answer)

    found = {
        str(path.relative_to(ctx.root)): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in tree.rglob("*")
        if path.is_file()
        and not path.is_symlink()
        and ".git" not in path.relative_to(tree).parts[:1]
    }
    ctx.check(found == expected, "every source file has the right content")
    with ctx.timed("rm_rf", flush=True):
        ctx.run(["rm", "-rf", tree, lua])
    ctx.check(not tree.exists() and not lua.exists(), "the trees are gone")


def archive_digests(archive: Path) -> dict[str, str]:
    """SHA-256 of each file, read straight from the archive."""
    digests: dict[str, str] = {}
    with (
        subprocess.Popen(["zstd", "-dcq", str(archive)], stdout=subprocess.PIPE) as unzip,
        tarfile.open(fileobj=unzip.stdout, mode="r|") as tar,
    ):
        for member in tar:
            if member.isreg():
                content = tar.extractfile(member)
                assert content is not None
                digests[member.name] = hashlib.sha256(content.read()).hexdigest()
    return digests
