# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 7.1.0 (2026-12-13)

### New Features

- <csr-id-a8a8545d9cba56345906bb8e45051f0edd4e0511/> expose macOS stat fields from the walker
  <!-- agent -->
  macOS inventories, backups, and cleanup tools need file ownership, mode,
  flags, and timestamps. The walker already asks getattrlistbulk for them,
  but drops most of the values before returning Metadata. Consumers have
  to lstat each path again to retrieve them.
  
  Keep the fields from returned attributes and populate the same fields
  from the existing stat fallback. Consume packed placeholders without
  using their contents. The new timestamps expose raw Unix seconds and
  the layout adds 40 bytes to Metadata and Entry.
  
  Supersedes https://github.com/Byron/dua-cli/pull/457

### Bug Fixes

- <csr-id-4728962e957943945a22550e5eb61489f7d5e728/> stop duplicating root paths that end in `..`
  <!-- agent -->
  `Entry::path()` joins `parent_path` and `file_name` to build the path
  that `walk()` reads. For `repro/sub`, those fields are `repro` and
  `sub`, so the join reconstructs `repro/sub`.
  
  For `repro/sub/..`, Rust's `Path::parent()` returns `repro/sub` and
  `Path::file_name()` returns `None`. The old fallback stored the
  whole root as the name while keeping `repro/sub` as the parent.
  Joining those fields sent `walk()` to `repro/sub/repro/sub/..`.
  
  Split a root only when it has a final file name. Otherwise, store
  the whole root as the name with an empty parent. In a directory
  `repro` containing `a.txt` and `sub`, walking `repro/sub/..` now
  yields that root and the children `repro/sub/../a.txt` and
  `repro/sub/../sub`.
  
  Keeping `..` preserves how Unix resolves it through symlinks. If
  `repro/link` points to `/tmp/elsewhere/nested`, then `repro/link/..`
  reaches `/tmp/elsewhere`. Removing `link/..` from the path text
  would change the target to `repro`.
  
  This restores the behavior fixed in a6b6f689 and lost in b1e16a0c.
  The regression test checks the root and its children with metadata
  enabled and skipped. The patch passed `make check-pre-push`,
  workspace Clippy with all targets and features, and `dua-core`
  test cross-checks for Windows and Linux.
- <csr-id-05b9b8ea4ae9d7fcc9ed7f5e6885613046223bb0/> include a README in crate packages
  Cargo omitted README.md from the dua-core package. Add a quick-start
  guide with an example and point the crate manifest at it so crates.io
  can display it.
  
  Check the package file list before and after the fix, inspect the
  generated manifest, and run the example against the extracted crate.
  Also run the dua-core tests and the workspace format check.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 7 commits contributed to the release over the course of 6 calendar days.
- 10 days passed between releases.
- 3 commits were understood as [conventional](https://www.conventionalcommits.org).
- 1 unique issue was worked on: [#454](https://github.com/Byron/dua-cli/issues/454)

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **[#454](https://github.com/Byron/dua-cli/issues/454)**
  - Stop duplicating root paths that end in `..` ([`4728962`](https://github.com/Byron/dua-cli/commit/4728962e957943945a22550e5eb61489f7d5e728))
- **Uncategorized**
  - Update changelogs prior to release ([`64caaaa`](https://github.com/Byron/dua-cli/commit/64caaaad581733b8fde3c7f59e095a6e90ea9b24))
  - Merge pull request #459 from Byron/keep-more-metadata ([`e71d9a0`](https://github.com/Byron/dua-cli/commit/e71d9a033e7f6daee58dae00e7cd7fa2aaf1d4e6))
  - Expose macOS stat fields from the walker ([`a8a8545`](https://github.com/Byron/dua-cli/commit/a8a8545d9cba56345906bb8e45051f0edd4e0511))
  - Merge pull request #456 from Byron/fix-incorrect-join ([`c7c5ae1`](https://github.com/Byron/dua-cli/commit/c7c5ae1a380ee9ce1470fab44c741d9c68a84b27))
  - Merge pull request #449 from Byron/dua-core-readme ([`2dbecd3`](https://github.com/Byron/dua-cli/commit/2dbecd353299bb3812f3b6c1033d7934f629c617))
  - Include a README in crate packages ([`05b9b8e`](https://github.com/Byron/dua-cli/commit/05b9b8ea4ae9d7fcc9ed7f5e6885613046223bb0))

</details>

## 7.0.0 (2026-12-03)

A breaking release that cleans up the API a little, while adding on-stat-thread support for
user-provided work via closure.

### New Features

- <csr-id-a34f19394820b2ed363b1627470f424d3b6d5450/> expose ready root events without waiting with `RootWalk::next_if_ready()`
  <!-- agent -->
  Let multi-root consumers drain available entries before blocking for
  another worker event. Share event handling with `Iterator::next` to
  preserve ordering, errors, and per-root completion.

### Bug Fixes

- <csr-id-60dae38d3f5955c42e4866d283105d7be979c140/> coalesce Linux traversal results across directories
  Pretty much a rubber-stamp.
  
  <!-- agent -->
  Small directories still produce one result-channel transfer each after
  enlarging metadata jobs. The home-directory benchmark takes about 761 ms
  versus pdu's 210 ms, and a traversal-only drain still takes about 702 ms.
  The consumer spends roughly 0.40 seconds in the kernel waking blocked
  senders. Increasing result queue capacity isolates this overhead but
  raises memory use above 200 MiB.
  
  Coalesce successful file-only Completion-order results into at most 512
  entries per worker without enlarging the bounded shared queue. Hold a
  root completion guard while its results are buffered, and flush before
  descent callbacks, root switches, errors, or parking. Initial root
  entries, ParentFirst walks, type-only walks, and rendezvous queues keep
  direct publication. Send directory-containing batches before scheduling their
  child reads, and discard buffers without blocking during cancellation.
  
  A regression with 128 small directories required 132 transfers before
  the change. It now shares transfers while preserving every entry,
  metadata, error, and completion event. Additional coverage checks that
  ancestors remain available to a descent callback waiting on its consumer
  and that directory entries are available before a queued child read runs.
  
  Before adding the directory publication check, eight warm-cache release runs
  reduced the home scan from 761 ms to 434 ms,
  with memory remaining near 49 MiB. Pdu still takes about 210 ms; this
  improves coordination overhead without claiming performance parity.

### Performance

- <csr-id-723c713073ee61e59e61de63ece25e4d257a9722/> reduce Linux traversal overhead
  <!-- agent -->
  Check directory entry names before resolving paths for the ignore list.
  Keep small metadata jobs available while workers are idle and use larger
  batches to amortize scheduling when the pool is busy. Read allocation
  directly from Linux metadata.
  
  Cover ignore aliases, metadata completeness, and sharing work with idle
  workers. Use Clippy-compatible patterns in the ignore test and the macOS
  inode filter.
- <csr-id-1e337216f4471bd51bfc98a41ed459e019f124de/> drain worker batches directly in RootWalk
  <!-- agent -->
  Keep the original worker batch iterator and attach the root index as
  entries are yielded. Share one pending field between initial root events
  and worker batches. Yield initial events in input order and release their
  buffer before reading the worker channel.
  
  Before consolidating the pending state, replaying preloaded 4- and
  64-entry batches on Apple silicon saved 2.5 and 3.0 ns per entry.
  Paired warm-cache stacks scans on APFS used 0.9–4.5% less user CPU,
  with wall-clock differences within variation.

### New Features (BREAKING)

- <csr-id-3eb9cacaf5ecb0c753fd006b6e933d1807ec2ddf/> introduce batch-only MultiWalk
  Mostly rubber-stamped after checking the dua-core API
  and simplifying it.
  
  <!-- agent -->
  Configure a walk with MultiWalk::prepare, then start it with paths,
  prepared entries, or stream_roots. MultiWalk::recv transfers whole
  entry batches and reports per-root completion and terminal worker
  failure. An optional visitor consumes entry batches during traversal
  while recv reports completion and failure.
  
  Migrate tree traversal and cleanup to forward worker batches and make
  serial aggregation consume them directly. Document when to use Walk or
  MultiWalk. Advance dua-core and its workspace dependency to 7.0.0.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 11 commits contributed to the release over the course of 29 calendar days.
- 30 days passed between releases.
- 5 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v7.0.0, dua-cli v3.1.0, safety bump dua-core v7.0.0 ([`c23b81d`](https://github.com/Byron/dua-cli/commit/c23b81d99f57b9b4f65bc22695052d1931f96c09))
  - Prepare changelog prior to release ([`2320109`](https://github.com/Byron/dua-cli/commit/23201096bf1c334e0017c133f6fec28875ad345e))
  - Merge pull request #436 from Byron/linux-performance ([`6c436d5`](https://github.com/Byron/dua-cli/commit/6c436d58edd8ec5a0678038ee8b5d4ea895bd7fa))
  - Introduce batch-only MultiWalk ([`3eb9cac`](https://github.com/Byron/dua-cli/commit/3eb9cacaf5ecb0c753fd006b6e933d1807ec2ddf))
  - Coalesce Linux traversal results across directories ([`60dae38`](https://github.com/Byron/dua-cli/commit/60dae38d3f5955c42e4866d283105d7be979c140))
  - Reduce Linux traversal overhead ([`723c713`](https://github.com/Byron/dua-cli/commit/723c713073ee61e59e61de63ece25e4d257a9722))
  - Merge pull request #440 from Byron/remove-staging ([`ee46d1f`](https://github.com/Byron/dua-cli/commit/ee46d1f75c9c08f2e5aa0c27386e3d9878e92bfe))
  - Drain worker batches directly in RootWalk ([`1e33721`](https://github.com/Byron/dua-cli/commit/1e337216f4471bd51bfc98a41ed459e019f124de))
  - Merge pull request #438 from mpasternak/perf/batch-traversal-events ([`5f95a29`](https://github.com/Byron/dua-cli/commit/5f95a29f574fef8b1ede7ccae8978537a9ec8087))
  - Expose ready root events without waiting with `RootWalk::next_if_ready()` ([`a34f193`](https://github.com/Byron/dua-cli/commit/a34f19394820b2ed363b1627470f424d3b6d5450))
  - Merge pull request #427 from raldone01/feat/windows_file_attributes ([`d682da7`](https://github.com/Byron/dua-cli/commit/d682da7c9c41f7dfe501dcbc7d0c067bcec88b36))

</details>

## 6.1.0 (2026-11-03)

### New Features

- <csr-id-7cfb8c0009585a34424cf58660fa88be9bad2338/> add typed Windows attributes behind unstable
  <!-- agent -->
  ### Added
  
  - Introduce `FileAttributes` with named, combinable flags and readable debug output.
  - Add an opt-in `unstable` feature for the Windows attribute API, keeping it available automatically to unit tests.
  
  ### Changed
  
  - Use concise tuple-style `FileType` debug output on macOS and Windows, such as `FileType(Directory)`.
  - Document query-specific attribute semantics without assuming directory enumeration returns a strict subset of flags.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 4 commits contributed to the release.
- 1 day passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v6.1.0 ([`ca235bd`](https://github.com/Byron/dua-cli/commit/ca235bdbd2bbac3643578b725450682fc141adac))
  - Add typed Windows attributes behind unstable ([`7cfb8c0`](https://github.com/Byron/dua-cli/commit/7cfb8c0009585a34424cf58660fa88be9bad2338))
  - Expose windows file attributes. Mirror std `FileType` `Debug` impl. ([`d41814e`](https://github.com/Byron/dua-cli/commit/d41814eec7b2809cb6e6d80497741a31cc5c6c39))
  - Merge pull request #426 from Byron/api-check ([`12fa207`](https://github.com/Byron/dua-cli/commit/12fa207e8c23bf16cceff27c064d68c4a6feb3fc))

</details>

## 6.0.0 (2026-11-02)

### Chore

- <csr-id-5eb55e711beec3874546af527334cbc6adb63834/> check Rust APIs during release planning
  Enable cargo api-check for both workspace packages. Cover all four CLI
  feature combinations and recursively inspect exposed dua-core APIs.
  
  Document the tool requirements and dry-run command, including the targeted
  rustdoc allowance needed when building historical release baselines.

### Documentation

- <csr-id-e6ab2a927c2933ea38f32793f2b01f8cc1ee1731/> fix links in public traversal documentation
  Replace links to the private Event type with prose so public rustdoc builds
  pass with warnings denied, as required by the API checker.

### Bug Fixes

- <csr-id-904203f8fcae7d5dd2b4b2983db2224f9526011c/> provide standard FileType traits on native platforms
  <!-- agent -->
  Consumers could format std::fs::FileType on Linux but the same code failed
  to compile for macOS and Windows. Derive Debug, PartialEq, Eq, and Hash on
  both native FileType types, retaining their existing Copy and Clone traits.
  No wrapper or platform API change is needed.

### Bug Fixes (BREAKING)

- <csr-id-d5114df1baad7f63c008fe725a6f4d4d0c4ce0e4/> retain filesystem paths in traversal errors
  Just looked at the production code and rubber-stamped the tests.
  All that really happens is a new error type that retains more information
  
  <!-- agent -->
  RootEvent and Walk previously yielded plain I/O errors, leaving consumers
  unable to identify a failing descendant. Return a typed dua_core::Error
  with the entry path, or the directory path when enumeration cannot identify
  an entry, and retain the original I/O error for kind and OS-code inspection.
  
  Keep sibling failures as separate iterator items. Update native and ordinary
  reads, streamed roots, prepared roots, cancellation, and CLI forwarding.
  Metadata errors remain attached to their Entry. Document the breaking API
  change and conversion back to io::Error.
  
  Regression coverage removes two sibling directories before descent in both
  orders and metadata modes; it also checks missing and streamed roots,
  original OS errors, source access, and conversion without losing context.
  The regression initially failed because io::Error has no path accessor.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 6 commits contributed to the release.
- 2 days passed between releases.
- 4 commits were understood as [conventional](https://www.conventionalcommits.org).
- 2 unique issues were worked on: [#421](https://github.com/Byron/dua-cli/issues/421), [#422](https://github.com/Byron/dua-cli/issues/422)

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **[#421](https://github.com/Byron/dua-cli/issues/421)**
  - Retain filesystem paths in traversal errors ([`d5114df`](https://github.com/Byron/dua-cli/commit/d5114df1baad7f63c008fe725a6f4d4d0c4ce0e4))
- **[#422](https://github.com/Byron/dua-cli/issues/422)**
  - Provide standard FileType traits on native platforms ([`904203f`](https://github.com/Byron/dua-cli/commit/904203f8fcae7d5dd2b4b2983db2224f9526011c))
- **Uncategorized**
  - Release dua-core v6.0.0, dua-cli v3.0.0, safety bump 2 crates ([`c74ed61`](https://github.com/Byron/dua-cli/commit/c74ed619a0e2f9ab9830cd5b863dc139e8f340eb))
  - Check Rust APIs during release planning ([`5eb55e7`](https://github.com/Byron/dua-cli/commit/5eb55e711beec3874546af527334cbc6adb63834))
  - Fix links in public traversal documentation ([`e6ab2a9`](https://github.com/Byron/dua-cli/commit/e6ab2a927c2933ea38f32793f2b01f8cc1ee1731))
  - Merge pull request #424 from Byron/better-error-handling ([`c392945`](https://github.com/Byron/dua-cli/commit/c392945c36444122f34fc5636985a4de1e0b300e))

</details>

## 5.0.2 (2026-10-31)

Add license files to the release package.

### Chore

- <csr-id-996041e739ed8d8e8f84da30efd49438ea4b4aad/> thanks clippy

### Commit Statistics

<csr-read-only-do-not-edit/>

- 5 commits contributed to the release.
- 6 days passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Thanks Clippy

<csr-read-only-do-not-edit/>

[Clippy](https://github.com/rust-lang/rust-clippy) helped 1 time to make code idiomatic. 

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v5.0.2 ([`bc03fed`](https://github.com/Byron/dua-cli/commit/bc03feddbdd946c16dd234a28b377d43c0688597))
  - Prepare changelog prior to dua-core release ([`3f954df`](https://github.com/Byron/dua-cli/commit/3f954dfd86f240dc079ab51eac73b6ef1d29ab4a))
  - Merge pull request #420 from blinxen/main ([`cca6d29`](https://github.com/Byron/dua-cli/commit/cca6d29f7ecfcf4181e296ddd384ec5f428299bf))
  - Thanks clippy ([`996041e`](https://github.com/Byron/dua-cli/commit/996041e739ed8d8e8f84da30efd49438ea4b4aad))
  - Add license link to dua-core so it gets published to crates.io too ([`55d0c54`](https://github.com/Byron/dua-cli/commit/55d0c5468f1a5e7631d955983a7eea88d2c336ca))

</details>

## 5.0.1 (2026-10-25)

### Bug Fixes

- <csr-id-67c857688e626f1016e8522fc3e4e4535cc23198/> fall back when macOS bulk directory reads are unavailable
  The new implementation can have a performance impact if the bulk reads are turned
  off, but this can be controlled with configuration so shouldn't be a problem.
  Also, it's for old systems.
  
  <!-- agent -->
  PowerPC and macOS before 10.10 do not provide getattrlistbulk, so
  unconditional native directory enumeration leaves dua-core consumers
  with an undefined symbol at link time.
  
  Select bulk reads from the target architecture and deployment version in
  build.rs. Respect MACOSX_DEPLOYMENT_TARGET, otherwise query the target
  compiler's default; unknown versions and architectures use ordinary
  directory reads. Keep the existing macOS entry/metadata API and preserve
  requested APFS clone metadata in the fallback.
  
  Review identified an unused 64 KiB allocation per directory in fallback
  builds. Make that buffer zero-sized, avoiding the heap allocation while
  keeping the shared reader layout and fallback behavior.
  
  Also omit clock_gettime before macOS 10.12, leaving the metadata probe's
  existing missing-clock behavior in place.
- <csr-id-b5ef2871a9db5936a6ba3b8b2a3124f8039ce6ad/> avoid reading past HEADER_SIZE in Windows ReadDir::entry_at
  `FILE_ID_BOTH_DIR_INFO` has a 104-byte fixed header (`HEADER_SIZE`) followed by `FileName: [u16; 1]` (2 bytes) and 6 bytes of trailing alignment padding (`size_of::<FILE_ID_BOTH_DIR_INFO>() == 112`).

### Commit Statistics

<csr-read-only-do-not-edit/>

- 5 commits contributed to the release.
- 10 days passed between releases.
- 2 commits were understood as [conventional](https://www.conventionalcommits.org).
- 1 unique issue was worked on: [#417](https://github.com/Byron/dua-cli/issues/417)

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **[#417](https://github.com/Byron/dua-cli/issues/417)**
  - Fall back when macOS bulk directory reads are unavailable ([`67c8576`](https://github.com/Byron/dua-cli/commit/67c857688e626f1016e8522fc3e4e4535cc23198))
- **Uncategorized**
  - Release dua-core v5.0.1 ([`467f3ec`](https://github.com/Byron/dua-cli/commit/467f3ec158a8bdc3fd4f79d7d885841beacf6ea3))
  - Merge pull request #418 from Byron/conditional-bulk-macos ([`fb5d863`](https://github.com/Byron/dua-cli/commit/fb5d863a93cf2a41357e8048bb546cb4f869c2ed))
  - Merge pull request #416 from kiranani/fix-windows-entry-at-oob-read ([`48c91c7`](https://github.com/Byron/dua-cli/commit/48c91c71fc82919ff0c993a2779da24920325a7a))
  - Avoid reading past HEADER_SIZE in Windows ReadDir::entry_at ([`b5ef287`](https://github.com/Byron/dua-cli/commit/b5ef2871a9db5936a6ba3b8b2a3124f8039ce6ad))

</details>

## 5.0.0 (2026-10-15)

### Bug Fixes

- <csr-id-90279fb2211655abbfb423535ed50e4ebad419bc/> prepare Options to remain stable by making them non-exhaustive

### Commit Statistics

<csr-read-only-do-not-edit/>

- 2 commits contributed to the release.
- 2 days passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v5.0.0 ([`605564f`](https://github.com/Byron/dua-cli/commit/605564f0b3e99632c27a472d0505a40d58fa52d4))
  - Prepare Options to remain stable by making them non-exhaustive ([`90279fb`](https://github.com/Byron/dua-cli/commit/90279fb2211655abbfb423535ed50e4ebad419bc))

</details>

## 4.2.0 (2026-10-13)

### New Features

- <csr-id-2989d30d43c035c9c9ff9eb8eff8584b6244cf12/> make walk result buffering configurable per worker
  <!-- agent -->
  Replace the fixed QUEUED_BATCHES_PER_WORKER constant with
  Options::queued_batches_per_worker and a chainable builder method. Use
  two queued batches per worker by default in both production and tests,
  preserving the original bounded buffering behavior.
  
  Consumers that pause to process entries can opt into a larger queue to
  keep traversal workers busy, trading memory for less idle time. A value
  of zero selects an unbuffered channel. Check the worker-count
  multiplication so excessive capacities cannot silently overflow.
  
  Update existing Options literals to inherit the new default. Verify the
  actual queue capacity with one and two workers, and exercise larger and
  unbuffered queues through the public single-root and multi-root walkers.

### Bug Fixes

- <csr-id-afbe487bd0d7b158b6b4ef9e80b4e0113f55eee6/> pass strict workspace Clippy on Rust 1.99
  <!-- agent -->
  Replace empty-container assertions with equality comparisons and empty
  string checks with inequality comparisons. This satisfies Clippy's
  assert_is_empty lint while showing actual values when assertions fail.
  
  Locally allow the deprecated fetch_update alias in directory identifier
  allocation. Its replacement, try_update, requires Rust 1.95, while
  dua-core supports Rust 1.88. Preserve the existing atomic update and
  overflow handling without raising the minimum supported Rust version.
- <csr-id-1ec599fea8dd9512164899fd9000802516d3409d/> keep verbatim paths verbatim when resolving relative paths on Windows
  When the current directory is verbatim (e.g. after `dua "\\?\D:\dir"`
  chdirs into a verbatim input path, or when dua runs from a verbatim cwd),
  `absolute_verbatim_path` resolved relative paths like "." into an
  already-verbatim absolute path, then fed it into the generic `\\` (UNC)
  branch and produced `\\?\UNC\?\D:\dir`. `CreateFileW` on that path fails
  with `ERROR_BAD_NETPATH` (os error 53), so `dua`/`dua aggregate` could not
  enumerate `\\?\` directories at all.
  
  An absolute path that already carries a `\\?\` or `\??\` prefix is now
  passed through untouched, matching Win32 verbatim semantics; `\\.\`,
  UNC and ordinary local paths are unchanged.
  
  Fixes https://github.com/Byron/dua-cli/issues/406

### Performance

- <csr-id-4ca76e103123d4f8f7516d8bad85af91cdb9f1d6/> let walk workers queue more batches ahead of the iterator
  The result channel held `threads * 2` batches. When the iterator's
  consumer pauses, each worker that finishes a batch then blocks until
  the consumer drains the channel, so the walk stops whenever the
  consumer is busy. A consumer that does real work per entry, such as
  parsing some of the files it's handed, spends much of its time waiting
  on workers that sat idle while it worked.
  
  Allow 128 batches per worker instead. The channel stays bounded, and
  `dua aggregate` is no slower. The unit tests that block a worker on a
  full channel fill two batches to do it, so they keep that bound.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 7 commits contributed to the release.
- 31 days passed between releases.
- 4 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v4.2.0 ([`2eeb1e8`](https://github.com/Byron/dua-cli/commit/2eeb1e88e7fbc2423b1b1d363be926731c94f82e))
  - Merge pull request #413 from dduugg/buffer-batches-ahead-of-consumer ([`4179fe2`](https://github.com/Byron/dua-cli/commit/4179fe275833edcfcb89ecf27112e1efe27b4076))
  - Pass strict workspace Clippy on Rust 1.99 ([`afbe487`](https://github.com/Byron/dua-cli/commit/afbe487bd0d7b158b6b4ef9e80b4e0113f55eee6))
  - Make walk result buffering configurable per worker ([`2989d30`](https://github.com/Byron/dua-cli/commit/2989d30d43c035c9c9ff9eb8eff8584b6244cf12))
  - Let walk workers queue more batches ahead of the iterator ([`4ca76e1`](https://github.com/Byron/dua-cli/commit/4ca76e103123d4f8f7516d8bad85af91cdb9f1d6))
  - Merge pull request #407 from Mathjk/fix/verbatim-path ([`8f8d25b`](https://github.com/Byron/dua-cli/commit/8f8d25b95963523be973243f9a23dfdbf15f8bb1))
  - Keep verbatim paths verbatim when resolving relative paths on Windows ([`1ec599f`](https://github.com/Byron/dua-cli/commit/1ec599fea8dd9512164899fd9000802516d3409d))

</details>

## 4.1.0 (2026-09-12)

### New Features

- <csr-id-c2c6f67d5bfc535e7d67ce695cf96697c74f1545/> stream roots and support cancellable walks
  Accept newly discovered roots in a running fixed-size worker pool. Keep
  per-root predicates and completion accounting, and prioritize submitted
  roots so existing directory trees cannot starve them.
  
  - Add `RootSender`, `stream_roots()`, and `Walk::next_cancellable()`.
  - Disconnect bounded output before joining workers during teardown.
  - Preserve native enumeration and bounded parallel metadata processing.
  - Cover independent completion, submission priority, input closure,
  full-channel shutdown, and cancellation.

### Performance

- <csr-id-249bdf3beab910d0d233815a7717676f1a0f1739/> parallelize I/O-bound macOS directory scans
  This was an issue I encountered on APFS, a directory created by rustc with
  more than 1m files in it. In that case, bulk reading is slow (while efficient),
  and it turned out to be better to detect this and switch over to stat-based traversal.
  
  While looking at the filesystem probing code more closely (and how it's not dependent
  on CPU performance by differntiating wall time from kernel time), I basically
  rubber-stamped all the other code. Too much to look at, too foreign by now.
  But it did look cleaned up, so 👍.
  
  <!-- agent -->
  The reported target-directory scan left one worker waiting inside
  `getattrlistbulk` at about 15% of a CPU core. Native directory collection also
  held an entire parent directory before publishing entries and child jobs.
  
  Probe at most two initial bulk buffers before publishing them. Compare
  calling-thread user and kernel CPU time with elapsed time, and select the
  existing parallel stat queue when both refills spend more time waiting than
  executing. Reopen through ordinary enumeration only after that decision,
  discarding the unpublished probe to avoid mixed cursors or duplicate entries.
  Keep bulk reads when the probe is CPU-bound. The initial probe deliberately
  does not adapt to later cache changes.
  
  Share streaming native traversal between ordering modes, preserve parent
  ordering and APFS metadata, and bound queued metadata jobs by processing
  new batches inline when the queue fills.
  
  Regression coverage checks scale-independent timing decisions, bounded
  probing and metadata backlogs, streamed child jobs, parent ordering, and
  stat/native parity for clones, resource forks, hard links and symlinks.
  The timing test failed against the provisional fixed latency policy; the
  queue-bound test failed without backpressure.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 6 commits contributed to the release over the course of 1 calendar day.
- 5 days passed between releases.
- 2 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v4.1.0, dua-cli v2.45.0 ([`65c197d`](https://github.com/Byron/dua-cli/commit/65c197d8a04430d8decc51fc4d5dff4405d14288))
  - Prepare changelog prior to release ([`19929e8`](https://github.com/Byron/dua-cli/commit/19929e811061d5678f5d196884e125236e16ea3c))
  - Merge pull request #399 from Byron/dua-clean ([`ed276c2`](https://github.com/Byron/dua-cli/commit/ed276c230b838b94ea5af7daff10ae5996f7b455))
  - Stream roots and support cancellable walks ([`c2c6f67`](https://github.com/Byron/dua-cli/commit/c2c6f67d5bfc535e7d67ce695cf96697c74f1545))
  - Merge pull request #401 from Byron/faster-bulk-traversal ([`46b8556`](https://github.com/Byron/dua-cli/commit/46b8556d1c17770ebfa443144376441609fc9b71))
  - Parallelize I/O-bound macOS directory scans ([`249bdf3`](https://github.com/Byron/dua-cli/commit/249bdf3beab910d0d233815a7717676f1a0f1739))

</details>

## 4.0.0 (2026-09-07)

### Performance (BREAKING)

- <csr-id-f643c7493c6ce48658983543d954fe4912f8e7fc/> avoid unnecessary metadata during deletion
  <!-- agent -->
  Deletion needs entry types, but every walk collected full sizes, timestamps,
  allocation information, and file identities. Add `Options::skip_metadata` and
  use directory-entry types without extra metadata lookups when available.
  macOS and Windows use standard enumeration for this mode; Windows roots
  query only attribute/tag information. Keep the native metadata readers for
  ordinary scans and preserve Windows verbatim-path handling.
  
  Drop per-entry deletion byte accounting. Successful removals use the existing
  scanned total; partial failures retain entry/error counts and display unknown
  bytes instead of collecting metadata solely for that notification.
  
  Local macOS/APFS release medians showed 0-11.5% lower deletion time, with
  wide-directory traversal up to 40% shorter; gains vary with tree shape.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 4 commits contributed to the release over the course of 7 calendar days.
- 8 days passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v4.0.0, safety bump dua-cli v3.0.0 ([`0e99238`](https://github.com/Byron/dua-cli/commit/0e992386d15275d08b4e1ef40196edb2a30dd799))
  - Merge pull request #397 from Byron/speed-up-deletions ([`97211e6`](https://github.com/Byron/dua-cli/commit/97211e69ec4e252760143b525ca4688a1309b544))
  - Avoid unnecessary metadata during deletion ([`f643c74`](https://github.com/Byron/dua-cli/commit/f643c7493c6ce48658983543d954fe4912f8e7fc))
  - Merge pull request #385 from Byron/io-format ([`3343158`](https://github.com/Byron/dua-cli/commit/3343158b234f9b45e2a0de4fe0ebe9dc56abbb28))

</details>

## 3.3.1 (2026-08-30)

### Performance

- <csr-id-95136995ea39b35e6575f9ae1c5df9618ff5c0a9/> compact traversal storage and snapshot replay
  Admittedly, this one I waved through, but looked at the new storage for
  a more tightly packed tree closely.
  The parts with DirectoryId I just skipped over, as they are the most invasive
  overall and touch a log of places.
  Fine with me, everything seems to work, and this is beyond the time I can spend
  on reviewing, while the value proposition is too high to skip it.
  
  <!-- agent -->
  ## Traversal storage
  
  - Replace `petgraph` with a 64-byte arena-backed tree and compact stable indices.
  - Store native filenames in one append-only arena and reuse deleted node slots.
  - Route parents through dense directory IDs and keep glob matches outside the filesystem topology.
  
  ## Snapshot replay
  
  - Lend names from reusable record buffers and reuse sibling-order buffers by depth.
  - Copy names only for retained entries and sort snapshots directly from arena bytes.
  - Preserve the V1 encoding, validation, and platform-native path handling.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 2 commits contributed to the release.
- 2 days passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v3.3.1, dua-cli v2.44.0 ([`9553f5d`](https://github.com/Byron/dua-cli/commit/9553f5d9e6c5aef939df00c945fddb51f25da349))
  - Compact traversal storage and snapshot replay ([`9513699`](https://github.com/Byron/dua-cli/commit/95136995ea39b35e6575f9ae1c5df9618ff5c0a9))

</details>

## 3.3.0 (2026-08-28)

### New Features

- <csr-id-c0005aa9f8f1f225f609eb89c7d09a98ebbcb163/> reuse workers when restarting a walk
  <!-- agent -->
  Retain a completed single-root walk pool and add `Walk::restart()` so callers
  that rescan a changing directory avoid rebuilding worker threads.
  
  Declare Rust 1.88 support for let-chain and integer-cast syntax.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 3 commits contributed to the release.
- 3 days passed between releases.
- 1 commit was understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v3.3.0 ([`6fed577`](https://github.com/Byron/dua-cli/commit/6fed577b904a12d548692978b34d187a0c74a86d))
  - Merge pull request #381 from Byron/reuse-walk-pool ([`28a7279`](https://github.com/Byron/dua-cli/commit/28a727921f55a5bb10449dfe2afa89a8eaffed39))
  - Reuse workers when restarting a walk ([`c0005aa`](https://github.com/Byron/dua-cli/commit/c0005aa9f8f1f225f609eb89c7d09a98ebbcb163))

</details>

## 3.2.0 (2026-08-25)

### New Features

- <csr-id-ddee9e48fdd90575c91006ee52c4088ddf028b68/> Match macOS `du` allocation accounting
  Mirror Apple FTS complete common/file attribute request and packed-invalid records so macOS allocation totals match /usr/bin/du. Reject unknown vnode types, round allocation bytes to 512-byte stat blocks, and fall back to symlink metadata for directories, firmlinks, and incomplete records.
  
  Layer optional APFS clone and data-fork attributes onto the same packed layout so the upstream clone-deduplication path remains intact.

### Bug Fixes

- <csr-id-b1e16a0cc5ea3792b477f5b38a2d98e88b4f53c3/> don't output colors when stdout isn't a terminal.
  This facilitates piping into a file.
- <csr-id-a6b6f6899910ca4960a972f6299640dc5ae66eb7/> a relative root ending in .. is mis-resolved

### Commit Statistics

<csr-read-only-do-not-edit/>

- 13 commits contributed to the release over the course of 9 calendar days.
- 10 days passed between releases.
- 3 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v3.2.0, dua-cli v2.43.0 ([`7baa926`](https://github.com/Byron/dua-cli/commit/7baa9266a593fd6b7f7568c741798d76660eb3ab))
  - Prepare changelog priot to release ([`c042449`](https://github.com/Byron/dua-cli/commit/c0424490a47477dd516c3f52bbb6d130b210c317))
  - Merge pull request #379 from nshcr/codex/macos-du-allocation-accounting ([`2262295`](https://github.com/Byron/dua-cli/commit/226229565fc978e22a14ff2531044c688c87e1ed))
  - Review ([`df12088`](https://github.com/Byron/dua-cli/commit/df12088f444aa934ed922ab360279fabdf7a5ea0))
  - Match macOS `du` allocation accounting ([`ddee9e4`](https://github.com/Byron/dua-cli/commit/ddee9e48fdd90575c91006ee52c4088ddf028b68))
  - Don't output colors when stdout isn't a terminal. ([`b1e16a0`](https://github.com/Byron/dua-cli/commit/b1e16a0cc5ea3792b477f5b38a2d98e88b4f53c3))
  - Merge pull request #377 from tamird/perf-compact-apfs-metadata ([`8b1d8da`](https://github.com/Byron/dua-cli/commit/8b1d8da2316834b034449138a746779ffa78419f))
  - Review ([`d812272`](https://github.com/Byron/dua-cli/commit/d8122729a9f41b69f80cc7e794ecb56e7f9d174e))
  - Shrink native macOS traversal metadata ([`6156641`](https://github.com/Byron/dua-cli/commit/61566414896f380c82c647fa39b4809c01a857ed))
  - A relative root ending in .. is mis-resolved ([`a6b6f68`](https://github.com/Byron/dua-cli/commit/a6b6f6899910ca4960a972f6299640dc5ae66eb7))
  - Merge pull request #371 from tamird/macos-apfs-clone-accounting ([`7231d83`](https://github.com/Byron/dua-cli/commit/7231d838d6dad0f4a2ac649959788ba6ec844853))
  - Review ([`0acd5fa`](https://github.com/Byron/dua-cli/commit/0acd5fa421d287a1a8ef8c6d6efc8244e0622940))
  - Count fully shared APFS clones once ([`6b3a231`](https://github.com/Byron/dua-cli/commit/6b3a23176f69f5f18b3eb87529d585dfb2f5b9cf))

</details>

## 3.1.0 (2026-08-15)

Support providing walk roots with their metadata already set due to bulk-reading.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 5 commits contributed to the release.
- 1 day passed between releases.
- 0 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v3.1.0, dua-cli v2.42.1 ([`9560df3`](https://github.com/Byron/dua-cli/commit/9560df3113868662a5c1922299371e5b1f75ed25))
  - Prepare changelog prior to release ([`b32d912`](https://github.com/Byron/dua-cli/commit/b32d91204c72dedb77d4ce7987b711944b05ad2a))
  - Merge pull request #369 from tamird/macos-prepared-roots ([`3b1659e`](https://github.com/Byron/dua-cli/commit/3b1659e47ae28b3facd1d7d261132023b2509d1a))
  - Review ([`ffb2a2e`](https://github.com/Byron/dua-cli/commit/ffb2a2ef0fc3b95c4d2e0ef07f228699aa750a44))
  - Reuse bulk metadata for macOS aggregation roots ([`d45a2f8`](https://github.com/Byron/dua-cli/commit/d45a2f85451d900b19770f1e64bddd201e9d7429))

</details>

## 3.0.0 (2026-08-14)

macOS specificy bulk-readtree implementation for 30% performance boost on supported filesystems.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 6 commits contributed to the release over the course of 9 calendar days.
- 9 days passed between releases.
- 0 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v3.0.0 ([`ac9766c`](https://github.com/Byron/dua-cli/commit/ac9766cdd01b6ea7ff81e76a8fd9e9332d12cbcc))
  - Prepare changelog prior to release ([`40c2816`](https://github.com/Byron/dua-cli/commit/40c28166a4beb903e87df85e23916f27e15ef26b))
  - Merge pull request #367 from tamird/macos-native-traversal ([`e68868c`](https://github.com/Byron/dua-cli/commit/e68868c1fd28d089baa91126998dc25fb5216e23))
  - Review ([`872b6be`](https://github.com/Byron/dua-cli/commit/872b6beffaf3f354dee3e1f670d4fe45615b76a8))
  - Avoid per-entry macOS metadata queries ([`7d115c0`](https://github.com/Byron/dua-cli/commit/7d115c014eff2f85ab60e82266f4f1beb4782598))
  - Merge pull request #362 from Byron/dua-lib ([`b6e7caf`](https://github.com/Byron/dua-cli/commit/b6e7cafd305c150834eb887e1de99bcdd3fca85d))

</details>

## 2.41.1 (2026-08-05)

The first release of the directory walk implementation of the `dua-cli`, to allow its usage in other places as well.

### Commit Statistics

<csr-read-only-do-not-edit/>

- 3 commits contributed to the release.
- 0 commits were understood as [conventional](https://www.conventionalcommits.org).
- 0 issues like '(#ID)' were seen in commit messages

### Commit Details

<csr-read-only-do-not-edit/>

<details><summary>view details</summary>

- **Uncategorized**
  - Release dua-core v2.41.1 ([`9fe4ce0`](https://github.com/Byron/dua-cli/commit/9fe4ce0f644b823cfec79db1eda9b02ff55a1c37))
  - Prepare changelog prior to `dua-core` release ([`965ce7c`](https://github.com/Byron/dua-cli/commit/965ce7cdbca6f4d8954e2f45d1967f4df786ddb1))
  - Extract filesystem walker into dua-lib ([`3b1c8cf`](https://github.com/Byron/dua-cli/commit/3b1c8cfbf206d92f60a33049dd741251024a027f))

</details>
