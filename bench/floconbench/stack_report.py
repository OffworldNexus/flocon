"""The markdown report of `bench/run stack`: overlayfs stacks of Flocon images, beside stacks of directories."""

from __future__ import annotations

import statistics
from collections.abc import Callable, Sequence
from typing import Any

from .report import table

MIB = 2**20
SAMPLE = 200  # names stat'ed and read in the shared directory, see inner/stack.py
SHARED = "usr/bin"  # the shared directory, see inner/stack.py


def median(runs: Sequence[dict[str, Any]], pick: Callable[[dict[str, Any]], float]) -> float:
    return statistics.median(pick(run) for run in runs)


def container_kernel_anon(memory: dict[str, Any]) -> float:
    """Anonymous and kernel memory of the container, in MiB: its processes and the daemons, and the slab it caused."""
    return (memory["anon"] + memory["kernel"]) / MIB


def machine(data: dict[str, Any]) -> list[str]:
    environment = data.get("environment", {})
    limits = environment.get("container_limits", {})
    memory = environment.get("memory_kib", 0) / 2**20
    commit = environment.get("suite_commit") or "unknown"
    dirty = " (uncommitted changes)" if environment.get("suite_dirty") else ""
    load = data.get("load_average")
    fs = data.get("filesystem", {})
    reflink = "yes" if fs.get("reflink") else "no"
    return [
        "## Machine",
        "",
        f"- CPU: {environment.get('cpu')}, {environment.get('cpus')} CPUs, {memory:.0f} GiB of memory",
        f"- Kernel: {environment.get('host_kernel')}; storage: `{environment.get('storage_fs')}`;"
        f" scratch: `{fs.get('type')}`, reflink {reflink}",
        f"- Container: {limits.get('cpus')} CPUs, memory {limits.get('memory')}",
        f"- Flocon under test: commit `{environment.get('flocon_commit') or 'unknown'}`, sha256"
        f" `{environment.get('flocon_sha256') or 'unknown'}`",
        f"- Suite commit: `{commit}`{dirty}; {environment.get('date')}",
        f"- Load average at the start: {load:.2f}" if load is not None else "- Load average: unknown",
        "",
    ]


def limits_section(limits: dict[str, Any]) -> list[str]:
    plus = limits.get("lowerdir_plus", {})
    option = limits.get("mount_option", {})
    return [
        "## Limits",
        "",
        f"- One overlay, `lowerdir+` (new mount API): {plus.get('max_layers')} layers at most, of"
        f" {plus.get('ceiling')} asked. Above it: `{plus.get('refusal_above') or 'accepted'}`",
        f"- One overlay, mount option `lowerdir=` (mount(2)): {option.get('max_layers')} layers, in"
        f" {option.get('option_bytes')} bytes. Above it: `{option.get('refusal_above') or 'accepted'}`."
        " An option string over 4095 bytes is refused before the kernel is asked",
        "- Levels: 1 is one overlay over the images. A stack above the limit is 2: overlays of the limit's size under"
        " one more overlay on top.",
        f"- Container pids limit: `{limits.get('pids_max')}`. Each daemon runs several threads, so a low limit stops"
        " the mounts before the memory does: the stop notes say which one it was.",
        "",
    ]


def stop_notes(rows: Sequence[dict[str, Any]]) -> list[str]:
    return [
        f"- {row['requested']} images: stopped after {row['mounted']} mounts: {row['runs'][0]['stopped']}"
        for row in rows
        if row["mounted"] < row["requested"] and row["runs"]
    ]


def flocon_section(rows: Sequence[dict[str, Any]]) -> list[str]:
    time_rows, access_rows, memory_rows = [], [], []
    for row in rows:
        runs = row["runs"]
        if not runs:
            continue
        key = str(row["mounted"])  # the label is what was mounted: a row never stands for another count
        time_rows.append([
            key,
            str(row["requested"]),
            str(row["levels"]),
            f"{row['images_written_s']:.1f}",
            f"{median(runs, lambda r: r['mount_images_ms']):.1f}",
            f"{median(runs, lambda r: r['mount_stack_ms']):.2f}",
            f"{median(runs, lambda r: r['first_access_ms']):.2f}",
            f"{median(runs, lambda r: r['readdir_ms']):.2f}",
            f"{median(runs, lambda r: r['usable_ms']):.1f}",
        ])  # fmt: skip
        access_rows.append([
            key,
            f"{median(runs, lambda r: r['stat_first_us']):.1f}",
            f"{median(runs, lambda r: r['stat_second_us']):.1f}",
            f"{median(runs, lambda r: r['read_first_us']):.1f}",
            f"{median(runs, lambda r: r['read_second_us']):.1f}",
            f"{median(runs, lambda r: r['unmount_stack_ms']):.2f}",
            f"{median(runs, lambda r: r['unmount_images_ms']):.1f}",
        ])  # fmt: skip
        memory_rows.append([
            key,
            str(runs[0]["daemons_after_mount"]["count"]),
            str(runs[0]["daemons_after_mount"].get("threads", 0)),
            f"{runs[0]['daemons_after_mount']['pss_kib'] / 1024:.1f}",
            f"{runs[0]['daemons_after_mount']['rss_kib'] / 1024:.1f}",
            f"{container_kernel_anon(runs[0]['memory_before']):.1f}",
            f"{median(runs, lambda r: container_kernel_anon(r['memory_after_first'])):.1f}",
            f"{median(runs, lambda r: container_kernel_anon(r['memory_after_walk'])):.1f}",
        ])  # fmt: skip
    return [
        "## Stacks of Flocon images: A1",
        "",
        "One Flocon image per package, each mounted by the binary under test, stacked with overlayfs. Medians of the"
        " repeats (one repeat above 1,000 images). Each repeat mounts afresh. `First access` is the first read of a"
        " file from the top image and one from the bottom, right after the stack is mounted. Then `readdir`, then"
        f" `stat` and `read` over up to {SAMPLE} names of `usr/bin`, which every image adds to.",
        "",
        "Cold: the page cache of the image files is dropped before each mount, and every daemon is new, so both the"
        " data and the names of a stack are cold.",
        "",
        "Timing:",
        "",
        *table(
            ["Images mounted", "Asked", "Levels", "Built so far (s)", "Mount all images (ms)", "Mount the stack (ms)",
             "First access (ms)", "readdir (ms)", "Usable (ms)"],  # fmt: skip
            time_rows,
        ),
        "",
        "Access, in µs per name, and the unmounts:",
        "",
        *table(
            ["Images mounted", "stat, 1st", "stat, 2nd", "read, 1st", "read, 2nd", "Unmount the stack (ms)",
             "Unmount the images (ms)"],  # fmt: skip
            access_rows,
        ),
        "",
        "Memory of the container (anonymous and kernel, MiB) and of the daemons (MiB):",
        "",
        *table(
            ["Images mounted", "Daemons", "Threads of the daemons", "Daemons, PSS", "Daemons, RSS", "Before the mounts",
             "After the first access", "After the walk"],  # fmt: skip
            memory_rows,
        ),
        "",
        "Built so far (s) is the time to make, write and complete every image up to this row, including the images of"
        " the smaller rows. Usable is the mount of all images, the mount of the stack and the first access.",
        "",
        *stop_notes(rows),
        "",
    ]


def directories_section(rows: Sequence[dict[str, Any]]) -> list[str]:
    body = []
    for row in rows:
        runs = row["runs"]
        if not runs:
            continue
        first = runs[0]  # a later repeat finds the names of the layers cached: it gives no first time
        body.append([
            str(row["requested"]),
            str(row["levels"]),
            f"{row['layers_written_s']:.1f}",
            f"{first['mount_ms']:.2f}",
            f"{first['first_access_ms']:.2f}",
            f"{first['readdir_ms']:.2f}",
            f"{first['usable_ms']:.2f}",
            f"{first['stat_first_us']:.1f}",
            f"{median(runs, lambda r: r['stat_second_us']):.1f}",
            f"{first['read_first_us']:.1f}",
            f"{median(runs, lambda r: r['read_second_us']):.1f}",
            f"{median(runs, lambda r: r['unmount_ms']):.2f}",
            f"{median(runs, lambda r: container_kernel_anon(r['memory_after_walk'])):.1f}",
        ])  # fmt: skip
    return [
        "## Comparison: directories as layers",
        "",
        "The same stack of package-sized directories, mounted by overlayfs alone. Not Flocon: a labelled comparison."
        " The page cache of the files read is dropped before each mount. The dentries of the disk file system are not"
        " (a container cannot drop them), so here the names are warm. Mount, first access, readdir, usable and the"
        " `1st` columns are from the first repeat only, since later ones find more cached; the rest are medians.",
        "",
        *table(
            ["Layers", "Levels", "Built so far (s)", "Mount (ms)", "First access (ms)", "readdir (ms)", "Usable (ms)",
             "stat, 1st (µs)", "stat, 2nd (µs)", "read, 1st (µs)", "read, 2nd (µs)", "Unmount (ms)",
             "Memory after the walk (MiB)"],  # fmt: skip
            body,
        ),
        "",
    ]


def writable_section(rows: Sequence[dict[str, Any]]) -> list[str]:
    lines = ["## Writable layer, cloning and deleting: A2", ""]
    empty = [
        [str(row["mounted"]), str(row["levels"]),
         f"{statistics.median(run['create_ms'] for run in row['empty']):.2f}",
         f"{statistics.median(run['unmount_ms'] for run in row['empty']):.2f}"]
        for row in rows if row.get("empty")
    ]  # fmt: skip
    lines += [
        "A new, empty writable layer over the stack: a directory and a mount. Nothing is copied.",
        "",
        *table(["Images", "Levels", "Create and mount (ms)", "Unmount (ms)"], empty),
        "",
    ]
    row = next((row for row in rows if row.get("writable")), None)
    if row is None:
        return [*lines, "No writable-layer measurement: no stack was mounted at the largest count.", ""]
    writable = row["writable"]
    steps = [[f"Lookups: the first `stat` of each of {writable['changes']} files",
              f"{writable['lookup_ms']:.1f}", "-", "-"]]  # fmt: skip
    steps.append([
        f"Changes: a copy-up of each of {writable['changes']} files",
        f"{writable['change_ms']:.1f}",
        f"{writable['changed_bytes'] / MIB:.2f}",
        f"{writable['change_disk_bytes'] / MIB:.2f}",
    ])  # fmt: skip
    for clone in writable["clones"]:
        kind = clone["kind"]
        flag = "--reflink=never" if kind == "copy" else "--reflink=always"
        steps.append([f"Clone, `cp -a {flag}`", f"{clone['clone_ms']:.1f}",
                      f"{clone['data_bytes'] / MIB:.2f}", f"{clone['disk_bytes'] / MIB:.2f}"])  # fmt: skip
        if "mount_ms" in clone:
            steps.append([f"Clone ({kind}), mount it", f"{clone['mount_ms']:.2f}", "-", "-"])
        steps.append([f"Clone ({kind}), delete at once: rename into the trash", f"{clone['rename_ms']:.2f}", "-", "-"])
        steps.append([f"Clone ({kind}), delete the trash: `rm -rf`", f"{clone['cleanup_ms']:.1f}", "-",
                      f"{-clone['freed_bytes'] / MIB:.2f}"])  # fmt: skip
    steps.append(["Delete in place: `rm -rf` of the layer", f"{writable['delete_in_place_ms']:.1f}", "-",
                  f"{-writable['delete_in_place_freed_bytes'] / MIB:.2f}"])  # fmt: skip
    steps.append(["Unmount the layer", f"{writable['layer_unmount_ms']:.2f}", "-", "-"])
    return [
        *lines,
        f"On {writable['layers']} of {row['requested']} images asked ({row['levels']} level(s)). Data is the size of"
        " the bytes in the files; Disk is the growth of the disk's used blocks after a sync, so blocks that are shared"
        " add nothing. A negative Disk"
        " is blocks given back.",
        "",
        "The files to change are looked up first, and timed apart from their copy-up. The walk before had already"
        f" looked up at most {SAMPLE} names of `{SHARED}` on the same images: those are found cached.",
        "",
        *table(["Step", "Time (ms)", "Data (MiB)", "Disk (MiB)"], steps),
        "",
    ]


def large_section(data: dict[str, Any]) -> list[str]:
    large = data.get("large") or {}
    rows = [
        [
            f"{row['mib']} MiB",
            f"{row['copy_ms']:.1f}",
            f"{row['disk_bytes'] / MIB:.2f}",
            f"{row['allocated_bytes'] / MIB:.2f}",
            "yes" if row["shared"] else "no",
            f"{row['rewrite_ms']:.2f}",
        ]
        for row in large.get("files", [])
    ]
    lines = [
        "## Large files: A2",
        "",
        "A one-byte write to the last byte of a file of the lowest image. The first write copies the whole file up"
        " (`fsync=auto` makes it wait for the disk); the second finds the copy. `Shared` is yes when the disk grew by"
        " less than half the file: then the copy shares blocks, and the write did not copy the data.",
        "",
        *table(["File", "First write (ms)", "Disk after copy-up (MiB)", "Allocated (MiB)", "Shared",
                "Second write (ms)"], rows),  # fmt: skip
        "",
    ]
    if data.get("build"):
        lines += [f"Making and writing the big image took {data['build']['big_image_s']:.1f} s.", ""]
    meta = large.get("metacopy", {})
    if "options" in meta:
        lines += [
            f"With `{', '.join(meta['options'])}`, the largest file:",
            "",
            *table(
                ["Change", "Time (ms)", "Disk (bytes)"],
                [
                    ["`chmod`", f"{meta['chmod_ms']:.2f}", f"{meta['chmod_disk_bytes']}"],
                    ["One-byte write", f"{meta['write_ms']:.1f}", f"{meta['write_disk_bytes']}"],
                ],
            ),
            "",
        ]
    for attempt in meta.get("tried", []):
        if "options" not in meta or attempt["options"] != meta["options"]:
            lines.append(f"- metacopy refused with `{', '.join(attempt['options'])}`: `{attempt['refusal']}`")
    return [*lines, ""]


def checks_section(data: dict[str, Any]) -> list[str]:
    checks = data.get("checks", [])
    lines = [f"## Checks: {sum(1 for c in checks if c['ok'])} of {len(checks)} pass", ""]
    for check in checks:
        mark = "pass" if check["ok"] else "**FAIL**"
        detail = f" ({check['detail']})" if check.get("detail") else ""
        lines.append(f"- {mark}: {check['name']}{detail}")
    return [*lines, ""]


def render(data: dict[str, Any]) -> str:
    lines = [f"# Overlayfs stacks of Flocon images: {data['status']}", ""]
    if data.get("error"):
        lines += [f"The run stopped: `{data['error']}`", ""]
    lines += machine(data)
    lines += limits_section(data.get("limits", {}))
    lines += flocon_section(data.get("flocon", []))
    lines += directories_section(data.get("directories", []))
    lines += writable_section(data.get("flocon", []))
    lines += large_section(data)
    lines += checks_section(data)
    return "\n".join(lines)
