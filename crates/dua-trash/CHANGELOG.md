# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 0.1.0 (2026-12-13)

### New Features

- <csr-id-62a7d73248cda455e2dbb450152cc6c7b65a4f11/> use the native Windows Recycle Bin
  Dua needs the Windows-assigned path to keep track of items after
  trashing, including when several items have the same name. Request
  recycling through the Shell's ITransferSource::RecycleItem and return
  the original and resulting filesystem paths.
  
  Resolve the on-disk name without following the final reparse point.
  Use an STA worker when the caller already has a multithreaded COM
  apartment. Run native Windows round-trip tests in CI alongside the
  existing macOS coverage.
- <csr-id-1f7213e871d8f87c730f134ca0032dc5af7d40bd/> implement the freedesktop Trash Specification on Linux
  Dua needs both the original path and the actual trash location to
  restore entries in a later invocation, including when their original
  names collide in the trash.
  
  Use the XDG home trash for entries on its mount. On other mounts,
  prefer a sticky, non-symlink .Trash directory and fall back to a
  private .Trash-$uid. Identify mounts by their Linux mount IDs so bind
  mounts can have their own trash even when the device numbers match.
  
  Create the byte-escaped .trashinfo record with exclusive creation before
  moving the payload. Use a no-replace rename and remove the reserved
  record after a failed move. Keep directory moves independent of their
  subtree size by omitting the recommended size-cache update.
  
  Exercise home and volume placement, metadata, symlinks, directory
  round-trips, name collisions, and metadata cleanup on failure.
- <csr-id-21c478b6080d8a8c411f02d3ac15e646f37f8900/> add a native macOS Trash crate
  Dua needs the system-assigned Trash location to restore an item after
  the process exits, including when the platform renames it on collision.
  Expose both absolute paths and a platform support check through a
  standalone workspace crate.
  
  Use Foundation's NSFileManager on macOS. Resolve the original entry
  through a native file reference to preserve its identity across
  firmlinks and its exact name across case-insensitive lookups. Keep the
  directory requirement of trailing slashes and dot components. Check
  paths before URL construction so reserved invalid paths produce an I/O
  error. Return Unsupported on builds without a backend.
  
  The initial tests failed to compile without the new API. Regression
  tests cover files, directories, symlinks, hard links, name collisions,
  aliases, and invalid traversal. Run round trips through the account's
  Trash in the dedicated macOS CI job and allow local opt-in.
  
  Validated with make tests, workspace Clippy and formatting, native and
  Intel-target macOS round trips, and a Linux-target check of the fallback.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 5 commits contributed to the release.
- 3 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Update changelogs prior to release ([`64caaaa`](https://github.com/Byron/dua-cli/commit/64caaaad581733b8fde3c7f59e095a6e90ea9b24))
  - Merge pull request #460 from Byron/dua-trash ([`82914fe`](https://github.com/Byron/dua-cli/commit/82914fe14a9234fc2b1fc79925771c0ebaacb6ca))
  - Use the native Windows Recycle Bin ([`62a7d73`](https://github.com/Byron/dua-cli/commit/62a7d73248cda455e2dbb450152cc6c7b65a4f11))
  - Implement the freedesktop Trash Specification on Linux ([`1f7213e`](https://github.com/Byron/dua-cli/commit/1f7213e871d8f87c730f134ca0032dc5af7d40bd))
  - Add a native macOS Trash crate ([`21c478b`](https://github.com/Byron/dua-cli/commit/21c478b6080d8a8c411f02d3ac15e646f37f8900))

</details>
