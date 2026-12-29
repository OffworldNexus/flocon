"""Stacks of Flocon images: the parts that decide what is measured, and what the report says.

Run with `uv run --no-project python -m unittest discover -s bench/tests`.
"""

from __future__ import annotations

import argparse
import errno
import os
import sys
import tempfile
import unittest
from collections.abc import Sequence
from pathlib import Path
from typing import Any
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from floconbench import cli, docker, stack_report
from floconbench.config import STACK_MAX_LAYERS, TOOLS_IMAGE, USERLAND_IMAGE
from floconbench.docker import Limits
from floconbench.inner import stack

MIB = 2**20


class Counts(unittest.TestCase):
    def test_a_list_of_counts_is_sorted_without_repeats(self) -> None:
        self.assertEqual(cli.counts("1000,10,100,10"), [10, 100, 1000])

    def test_zero_and_above_the_ceiling_are_refused(self) -> None:
        for text in ("0", f"{STACK_MAX_LAYERS + 1}", "ten"):
            with self.subTest(text=text), self.assertRaises(argparse.ArgumentTypeError):
                cli.counts(text)

    def test_the_stack_command_is_parsed_with_its_defaults(self) -> None:
        args = cli.parser().parse_args(["stack"])
        self.assertEqual(args.command, "stack")
        self.assertEqual(args.layers, [10, 100, 1000, STACK_MAX_LAYERS])
        self.assertEqual(args.repeat, 3)


class LargestCount(unittest.TestCase):
    def test_finds_the_boundary_of_a_limit(self) -> None:
        for limit in (1, 2, 500, 999, 4096):
            with self.subTest(limit=limit):
                self.assertEqual(stack.largest(lambda count, limit=limit: count <= limit, 10000), limit)

    def test_the_ceiling_is_returned_when_everything_works(self) -> None:
        self.assertEqual(stack.largest(lambda count: True, 10000), 10000)

    def test_zero_when_nothing_works(self) -> None:
        self.assertEqual(stack.largest(lambda count: False, 10000), 0)

    def test_it_probes_about_log_n_counts(self) -> None:
        probes: list[int] = []

        def works(count: int) -> bool:
            probes.append(count)
            return count <= 500

        stack.largest(works, 10000)
        self.assertLessEqual(len(probes), 16)


class Levels(unittest.TestCase):
    """A stack bigger than one overlay is cut into overlays of the limit's size, under one more."""

    def test_a_stack_that_fits_is_mounted_flat(self) -> None:
        lowers = [Path(f"/l/{index}") for index in range(5)]
        self.assertEqual(stack.mount_middles(lowers, Path("/s"), 5), (lowers, []))

    def test_a_bigger_stack_is_cut_in_the_limit_sized_pieces(self) -> None:
        mounted: list[tuple[Path, list[Path]]] = []

        def fake_mount(target: Path, lowers: Sequence[Path], *rest: object) -> None:
            mounted.append((target, list(lowers)))

        lowers = [Path(f"/l/{index}") for index in range(7)]
        with (
            mock.patch.object(stack, "mount_overlay", side_effect=fake_mount),
            mock.patch.object(Path, "mkdir"),
        ):
            tops, middles = stack.mount_middles(lowers, Path("/s"), 3)
        self.assertEqual([len(group) for _, group in mounted], [3, 3, 1])
        self.assertEqual(tops, middles)
        self.assertEqual(len(tops), 3)
        self.assertEqual(mounted[0][1], lowers[0:3])
        self.assertEqual(mounted[2][1], lowers[6:7])


class Images(unittest.TestCase):
    def test_an_image_is_the_same_each_time(self) -> None:
        self.assertEqual(stack.plan(7), stack.plan(7))
        self.assertEqual(stack.content(7, "usr/bin/x", 64), stack.content(7, "usr/bin/x", 64))

    def test_every_image_adds_two_files_to_the_shared_directory(self) -> None:
        for index in (0, 1, 999):
            with self.subTest(index=index):
                shared = [path for path, _ in stack.plan(index) if path.startswith(stack.SHARED_DIR + "/")]
                self.assertEqual(len(shared), 2)
                self.assertTrue(all(path.split("/")[-1].startswith(f"tool-{index:05}-") for path in shared))

    def test_a_shared_library_name_comes_back_every_64_images(self) -> None:
        def libs(index: int) -> list[str]:
            return [path for path, _ in stack.plan(index) if path.startswith(stack.SHARED_LIBS + "/")]

        self.assertEqual(libs(3), libs(3 + stack.SHARED_NAMES))
        self.assertNotEqual(libs(3), libs(4))

    def test_sizes_are_within_bounds_and_files_are_listed_once(self) -> None:
        for index in (0, 5, 500):
            with self.subTest(index=index):
                files = stack.plan(index)
                self.assertTrue(all(1 <= size <= stack.SIZE_MAX for _, size in files))
                self.assertEqual(len({path for path, _ in files}), len(files))

    def test_the_expected_content_of_a_tool_is_its_planned_size(self) -> None:
        path, expected = stack.bin_file(4, 1)
        self.assertEqual(path, f"{stack.SHARED_DIR}/tool-00004-1")
        self.assertEqual(len(expected), dict(stack.plan(4))[path])

    def test_a_package_is_written_as_planned(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            point = Path(directory)
            stack.write_package(point, 2)
            for path, size in stack.plan(2):
                self.assertEqual((point / path).stat().st_size, size)


class Mounts(unittest.TestCase):
    def test_the_mount_option_lists_the_layers_top_first(self) -> None:
        paths = [Path(f"/scratch/stack/layers/{index:05}") for index in range(3)]
        self.assertEqual(
            stack.option_string(paths),
            b"lowerdir=/scratch/stack/layers/00000:/scratch/stack/layers/00001:/scratch/stack/layers/00002",
        )

    def option_of(self, length: int) -> list[Path]:
        """One path, so that the option string `lowerdir=<path>` is exactly `length` bytes."""
        return [Path("/" + "a" * (length - len("lowerdir=") - 1))]

    def test_an_option_string_of_one_page_is_passed_to_the_kernel(self) -> None:
        with mock.patch.object(stack, "LIBC") as libc:
            libc.mount.return_value = 0
            stack.mount_option(Path("/mnt"), self.option_of(stack.OPTION_PAGE))
        libc.mount.assert_called_once()

    def test_an_option_string_over_one_page_is_refused_before_the_kernel_is_asked(self) -> None:
        with mock.patch.object(stack, "LIBC") as libc:
            with self.assertRaises(stack.MountError) as caught:
                stack.mount_option(Path("/mnt"), self.option_of(stack.OPTION_PAGE + 1))
        libc.mount.assert_not_called()
        self.assertEqual(caught.exception.errno, errno.E2BIG)
        self.assertIn("over one page", str(caught.exception))


class Report(unittest.TestCase):
    def fake_run(self, requested: int, mounted: int, stopped: str = "") -> dict[str, Any]:
        memory = {"anon": 100 * MIB, "kernel": 20 * MIB, "file": 0, "limit": None}
        return {
            "mounted": mounted, "stopped": stopped, "mount_images_ms": 10.0, "mount_stack_ms": 1.0,
            "first_access_ms": 0.5, "readdir_ms": 0.2, "usable_ms": 12.0,
            "stat_first_us": 3.0, "stat_second_us": 1.0, "read_first_us": 4.0, "read_second_us": 2.0,
            "unmount_stack_ms": 0.1, "unmount_images_ms": 5.0,
            "daemons_after_mount": {
                "count": mounted, "measured": mounted, "pss_kib": 2048, "rss_kib": 4096, "threads": 8 * mounted,
            },
            "memory_before": memory, "memory_after_first": memory, "memory_after_walk": memory,
        }  # fmt: skip

    def flocon_row(self, requested: int, mounted: int | None = None, stopped: str = "") -> dict[str, Any]:
        mounted = requested if mounted is None else mounted
        return {
            "requested": requested, "levels": stack.levels_for(mounted, 500), "mounted": mounted,
            "images_written_s": 3.0, "images_mib": 2.0,
            "runs": [self.fake_run(requested, mounted, stopped)],
        }

    def dir_row(self, requested: int) -> dict[str, Any]:
        run = {k: v for k, v in self.fake_run(requested, requested).items() if not k.startswith("daemons")}
        run["mount_ms"] = 1.0
        run["unmount_ms"] = 0.2
        return {"requested": requested, "levels": 1, "layers_written_s": 1.0, "runs": [run]}

    def data(self, **extra: Any) -> dict[str, Any]:
        base: dict[str, Any] = {
            "status": "ok", "environment": {"cpu": "x", "cpus": 8, "memory_kib": 2**20 * 16},
            "filesystem": {"type": "ext4", "reflink": False},
            "limits": {
                "lowerdir_plus": {"max_layers": 500, "ceiling": 10000, "refusal_above": "too many"},
                "mount_option": {"max_layers": 120, "option_bytes": 4000, "refusal_above": "one page"},
            },
            "flocon": [self.flocon_row(10), self.flocon_row(500)],
            "directories": [self.dir_row(10)],
            "checks": [{"name": "a check", "ok": True, "detail": ""}],
        }  # fmt: skip
        base.update(extra)
        return base

    def test_the_limit_of_one_overlay_is_in_the_limits(self) -> None:
        self.assertIn("500 layers at most", stack_report.render(self.data()))

    def test_a_stop_for_memory_is_named_with_its_count(self) -> None:
        data = self.data(flocon=[self.flocon_row(1000, mounted=640, stopped="memory: 90% of the container's limit")])
        text = stack_report.render(data)
        self.assertIn("1000 images: stopped after 640 mounts: memory: 90%", text)
        self.assertIn("| 640 | 1000 | 2 |", text)

    def test_a_row_is_labelled_with_what_was_mounted_and_never_with_the_asked_count(self) -> None:
        row = self.flocon_row(10000, mounted=6341, stopped="memory: 90%")
        row["empty"] = [{"create_ms": 1.0, "unmount_ms": 0.2}]
        text = stack_report.render(self.data(flocon=[row]))
        self.assertIn("| 6341 | 10000 | 2 |", text)
        self.assertNotIn("| 10000 | 10000 |", text)
        self.assertNotIn("| 10000 | 6341 |", text)
        self.assertIn("| 6341 | 2 | 1.00 | 0.20 |", text)  # the empty writable layer
        self.assertNotIn("| 10000 | 2 | 1.00 |", text)

    def test_first_time_figures_of_the_directory_comparison_come_from_the_first_repeat(self) -> None:
        """The later repeats find the names cached: a median of them would not be a first time."""
        row = self.dir_row(10)
        cold = {**row["runs"][0], "mount_ms": 91.0, "first_access_ms": 92.0, "readdir_ms": 93.0,
                "usable_ms": 183.0, "stat_first_us": 94.0, "read_first_us": 95.0}  # fmt: skip
        row["runs"] = [cold, row["runs"][0], row["runs"][0]]
        text = stack_report.render(self.data(directories=[row]))
        self.assertIn("| 91.00 | 92.00 | 93.00 | 183.00 | 94.0 | 1.0 | 95.0 | 2.0 |", text)

    def test_the_flocon_commit_is_printed(self) -> None:
        data = self.data(environment={"flocon_commit": "97a9914a69", "cpu": "x", "cpus": 1, "memory_kib": 2**20})
        self.assertIn("Flocon under test: commit `97a9914a69`", stack_report.render(data))

    def test_the_pids_limit_is_named_when_a_thread_cannot_start(self) -> None:
        failure = RuntimeError("flocon mount failed: fuse session failure: spawn worker 3: os error 11")
        with (
            mock.patch.object(stack, "mount_flocon", side_effect=failure),
            mock.patch.object(stack, "memory_pressure", return_value=""),
            mock.patch.object(stack, "pids_max", return_value="2457"),
        ):
            times, reason = stack.mount_images([(Path("/i"), Path("/p"))])
        self.assertEqual(times, [])
        self.assertIn("mount 1 failed", reason)
        self.assertIn("the container's pids limit is 2457", reason)

    def test_a_memory_stop_is_not_called_a_pids_limit(self) -> None:
        with (
            mock.patch.object(stack, "memory_pressure", return_value="memory: 90% reached"),
            mock.patch.object(stack, "mount_flocon") as mount,
        ):
            times, reason = stack.mount_images([(Path("/i"), Path("/p"))])
        mount.assert_not_called()
        self.assertEqual((times, reason), ([], "memory: 90% reached"))

    def test_the_pids_limit_reaches_the_container_only_when_asked(self) -> None:
        with (
            tempfile.TemporaryDirectory() as home,
            tempfile.NamedTemporaryFile() as binary,
            mock.patch.object(docker, "HOME", Path(home)),
            mock.patch.dict(os.environ, {"FLOCON_BIN": binary.name}),
            mock.patch.object(docker.subprocess, "run") as run,
        ):
            run.return_value.returncode = 0
            spec = {"id": "s", "kind": "stack", "backend": "flocon", "workload": "stack", "pids_limit": 100000}
            docker.run_spec(spec, Path(home), Path("/suite"), Limits(1, "1g"))
        command = list(run.call_args.args[0])
        self.assertEqual(command[command.index("--pids-limit") + 1], "100000")

    def test_a_failed_check_is_marked(self) -> None:
        data = {
            "status": "failed", "environment": {},
            "checks": [{"name": "dup", "ok": False, "detail": "3 differ"}],
        }  # fmt: skip
        self.assertIn("**FAIL**: dup (3 differ)", stack_report.render(data))

    def test_the_writable_layer_shows_its_levels_and_the_disk_it_added(self) -> None:
        clone = {
            "kind": "copy", "clone_ms": 9.0, "disk_bytes": 3 * MIB, "data_bytes": 3 * MIB, "mount_ms": 0.5,
            "unmount_ms": 0.1, "rename_ms": 0.1, "cleanup_ms": 4.0, "freed_bytes": 3 * MIB,
        }
        writable = {
            "layers": 2000, "changes": 1000, "lookup_ms": 24.0, "change_ms": 20.0, "change_disk_bytes": 0,
            "changed_bytes": 3 * MIB, "layer_unmount_ms": 0.3, "clones": [clone],
            "delete_in_place_ms": 6.0, "delete_in_place_freed_bytes": 3 * MIB,
        }
        row = {**self.flocon_row(2000), "levels": 2, "empty": [{"create_ms": 1.0, "unmount_ms": 0.2}],
               "writable": writable}  # fmt: skip
        text = stack_report.render(self.data(flocon=[row]))
        self.assertIn("On 2000 of 2000 images asked (2 level(s))", text)
        self.assertIn("| Lookups: the first `stat` of each of 1000 files | 24.0 | - | - |", text)
        self.assertIn("| Changes: a copy-up of each of 1000 files | 20.0 | 3.00 | 0.00 |", text)
        self.assertIn("`cp -a --reflink=never`", text)
        self.assertIn("| Clone (copy), delete the trash: `rm -rf` | 4.0 | - | -3.00 |", text)

    def test_the_big_file_table_marks_a_shared_copy_up(self) -> None:
        large = {
            "files": [{"mib": 256, "size": 256 * MIB, "copy_ms": 5.0, "disk_bytes": 0, "allocated_bytes": 0,
                       "rewrite_ms": 0.1, "shared": True}],  # fmt: skip
            "metacopy": {"tried": [{"options": ["metacopy=on"], "refusal": "create: Operation not permitted"}]},
        }
        text = stack_report.render(self.data(large=large))
        self.assertIn("| 256 MiB | 5.0 | 0.00 | 0.00 | yes | 0.10 |", text)
        self.assertIn("metacopy refused with `metacopy=on`: `create: Operation not permitted`", text)


PIDS_STOP = "mount 307 failed: flocon mount failed: spawn worker 3: os error 11 (the container's pids limit is 2457)"
MEMORY_STOP = "memory: anonymous and kernel memory reached 11060 MiB, 90% of the container's 12288 MiB"


class MountCheck(unittest.TestCase):
    """A failed mount is a failed run. Only a limit of the container may stop a stack above 1,000 images."""

    def test_a_failed_mount_below_the_full_stack_fails_the_check(self) -> None:
        ok, _ = stack.mount_check(10, 9, "mount 10 failed: flocon mount failed: boom")
        self.assertFalse(ok)

    def test_a_memory_stop_at_1000_or_fewer_fails_the_check(self) -> None:
        for count in (10, 100, 1000):
            with self.subTest(count=count):
                ok, _ = stack.mount_check(count, count - 1, MEMORY_STOP)
                self.assertFalse(ok)

    def test_a_pids_stop_at_1000_or_fewer_fails_the_check(self) -> None:
        ok, _ = stack.mount_check(1000, 306, PIDS_STOP)
        self.assertFalse(ok)

    def test_a_memory_stop_above_1000_passes_and_says_where_it_stopped(self) -> None:
        ok, detail = stack.mount_check(10000, 6341, MEMORY_STOP)
        self.assertTrue(ok)
        self.assertIn("stopped at 6341 of 10000", detail)

    def test_a_pids_stop_above_1000_passes(self) -> None:
        ok, _ = stack.mount_check(10000, 306, PIDS_STOP)
        self.assertTrue(ok)

    def test_a_failed_mount_above_1000_still_fails_the_check(self) -> None:
        ok, _ = stack.mount_check(10000, 5000, "mount 5001 failed: flocon mount failed: boom")
        self.assertFalse(ok)

    def test_a_full_stack_passes(self) -> None:
        self.assertEqual(stack.mount_check(10000, 10000, "")[0], True)

    def test_a_stop_without_a_reason_fails_above_1000(self) -> None:
        self.assertFalse(stack.mount_check(10000, 9999, "")[0])


class MountedRows(unittest.TestCase):
    def test_the_levels_follow_the_mounted_count_not_the_asked_one(self) -> None:
        self.assertEqual(stack.levels_for(500, 500), 1)
        self.assertEqual(stack.levels_for(501, 500), 2)
        self.assertEqual(stack.levels_for(6341, 500), 2)

    def test_runs_that_mounted_different_counts_are_not_medianed_together(self) -> None:
        runs = [{"mounted": 6341, "v": 1.0}, {"mounted": 6340, "v": 9.0}, {"mounted": 6341, "v": 3.0}]
        groups = stack.group_by_mounted(runs)
        self.assertEqual(sorted(groups), [6340, 6341])
        self.assertEqual([run["v"] for run in groups[6341]], [1.0, 3.0])


class WritableLayer(unittest.TestCase):
    def test_the_first_lookup_of_a_name_is_not_timed_as_part_of_its_copy_up(self) -> None:
        """A fake clock: a name costs a second the first time it is looked up, a change costs a millisecond."""
        clock = [0.0]
        known: set[str] = set()
        real_stat, real_write = os.stat, stack.write_byte

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shared = root / "mnt" / stack.SHARED_DIR
            shared.mkdir(parents=True)
            for index in range(3):
                (shared / f"tool-{index}").write_bytes(b"abc")

            def look_up(path: Any) -> None:
                if str(path).startswith(f"{shared}/") and str(path) not in known:
                    known.add(str(path))
                    clock[0] += 1.0

            def fake_stat(path: Any, *args: Any, **kwargs: Any) -> os.stat_result:
                look_up(path)
                return real_stat(path, *args, **kwargs)

            def fake_write(path: Path, offset: int, value: bytes) -> None:
                look_up(path)  # opening a name looks it up, when nothing has yet
                clock[0] += 0.001
                real_write(path, offset, value)

            with (
                mock.patch.object(stack, "mount_overlay"),
                mock.patch.object(stack, "unmount"),
                mock.patch.object(stack, "disk_used", return_value=0),
                mock.patch.object(stack, "write_byte", side_effect=fake_write),
                mock.patch.object(os, "stat", side_effect=fake_stat),
                mock.patch.object(stack.time, "perf_counter", side_effect=lambda: clock[0]),
            ):
                row = stack.writable_layer(3, [], root, root / "mnt", False, stack.Checks())
        self.assertAlmostEqual(row["lookup_ms"], 3000.0)
        self.assertAlmostEqual(row["change_ms"], 3.0)


class MountRecord(unittest.TestCase):
    def test_a_count_has_one_mount_check_that_any_failed_repeat_fails(self) -> None:
        checks = stack.Checks()
        mounts = [([1.0, 1.0], ""), ([1.0], "mount 2 failed: boom"), ([1.0, 1.0], "")]

        def fake_walk(*args: Any) -> None:
            args[-1]["first_access_ms"] = 0.0

        with mock.patch.multiple(
            stack,
            drop_caches=mock.DEFAULT, cgroup_memory=mock.DEFAULT, flocon_daemons=mock.DEFAULT,
            daemon_memory=mock.DEFAULT, unmount_stack=mock.DEFAULT, unmount_images=mock.DEFAULT,
            mount_stack=mock.DEFAULT, mount_images=mock.Mock(side_effect=mounts), walk=fake_walk,
        ):  # fmt: skip
            for repeat in range(3):
                stack.flocon_cycle(2, Path("/r"), Path("/m"), 500, repeat, checks, False, False, False)
        records = [item for item in checks.items if "all mounted" in item["name"]]
        self.assertEqual(len(records), 1)
        self.assertFalse(records[0]["ok"])
        self.assertIn("1 of 2 mounted", records[0]["detail"])


class ImageChoice(unittest.TestCase):
    """A stack mounts overlayfs: it runs in the userland image with the capability, and the binary under test is
    mounted in it, since the mounts are Flocon's."""

    def command_of(self, spec: dict[str, object]) -> list[str]:
        with (
            tempfile.TemporaryDirectory() as home,
            tempfile.NamedTemporaryFile() as binary,
            mock.patch.object(docker, "HOME", Path(home)),
            mock.patch.dict(os.environ, {"FLOCON_BIN": binary.name}),
        ):
            with mock.patch.object(docker.subprocess, "run") as run:
                run.return_value.returncode = 0
                docker.run_spec(spec, Path(home), Path("/suite"), Limits(1, "1g"))
        return list(run.call_args.args[0])

    def test_a_stack_runs_in_the_userland_image_with_sys_admin_and_the_binary_under_test(self) -> None:
        command = self.command_of({"id": "s", "kind": "stack", "backend": "flocon", "workload": "stack"})
        self.assertEqual(command[-3], USERLAND_IMAGE)
        self.assertIn("SYS_ADMIN", command)
        self.assertTrue(any(part.endswith(":/opt/flocon:ro") for part in command))

    def test_a_vm_benchmark_still_runs_in_the_tools_image(self) -> None:
        command = self.command_of({"id": "b", "kind": "bench", "backend": "blk-raw", "workload": "fio"})
        self.assertEqual(command[-3], TOOLS_IMAGE)
        self.assertNotIn("SYS_ADMIN", command)


if __name__ == "__main__":
    unittest.main()
