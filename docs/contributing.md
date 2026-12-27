# Contributing

Issues, pull requests and CI are on [our forge](https://forge.offworld.nexus/OffworldNexus/flocon). The GitHub repository
is a mirror that hosts this site. Branch from `develop`, and open your pull request against it.

## Tests

```bash
cargo test                  # behaviour, and random operations against a model
tests/conformance/run       # the usual torture tools for filesystems, in a container
```

The random test plays sequences of operations on the store and on a very simple filesystem in memory, and expects the
same files. It also simulates power cuts: it truncates the log at random past the last `fsync`, and expects a state that
existed. Give it more time with `PROPTEST_CASES=2000 cargo test --test model`.

`tests/conformance/run` needs Docker and `/dev/fuse`. It mounts a release build and runs:

| Name | What |
| --- | --- |
| `pjdfstest` | 8800 checks of POSIX semantics, compared with the native filesystem |
| `fsx` | Random reads, writes, `mmap`, holes and copies in one file |
| `stress` | `fsstress`: random operations by several processes, compared after a remount |
| `crash` | The same, with Flocon killed several times |

[VM tests and benchmarks](development/benchmarks.md) cover the rest: whole systems, databases, and speed.

## Packages

```bash
packaging/build nightly                # all formats, for this architecture, in dist/
packaging/test-install debian:13       # installs one in a container, and uses it
```

GitHub does the same for both architectures and all the distributions, after each merge that changes the program. It
then publishes the result as a pre-release.

## Documentation

```bash
uvx --python 3.13 zensical@0.1.8 build --strict   # what CI runs
uvx --python 3.13 zensical@0.1.8 serve            # preview
```

The images derive from one hand-made drawing. See the [mascot](brand/mascot-artwork.md).
