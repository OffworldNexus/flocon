# Changelog

## 0.2.0 (not released yet)

The first packaged version, rewritten from the prototype.

- **A complete Linux filesystem in one file:** owners, permissions, links, extended attributes, sparse files. It passes
  the 8789 checks of pjdfstest.
- **Two ways to use it:** `flocon mount` through FUSE, and `flocon virtiofs` for virtual machines, which can boot from
  an image.
- **Safe after a crash:** what `fsync` acknowledged stays, and the image is consistent without a repair.
- **Packages** for Debian, Ubuntu, Fedora, Rocky Linux, openSUSE, Alpine and Arch Linux, and a static binary.
- **Licence:** Apache 2.0, instead of WTFPL.

**Known limits:** heavy random writes in large files are slow, and can block other writes for most of a second.
Images made by the prototype cannot be opened. The image format may change again before 1.0.
