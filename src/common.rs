use crate::{crossdev, walk};
use anyhow::Context;
use byte_unit::{Byte, Unit, UnitType};
use serde::Deserialize;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use std::{fmt, path::Path};

/// Specifies a way to format bytes
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ByteFormat {
    /// metric format, based on 1000.
    #[serde(rename = "metric")]
    Metric,
    /// binary format, based on 1024
    #[serde(rename = "binary")]
    Binary,
    /// raw bytes, without additional formatting
    #[serde(rename = "bytes")]
    Bytes,
    /// only gigabytes without smart-unit
    #[serde(rename = "gb")]
    GB,
    /// only gibibytes without smart-unit
    #[serde(rename = "gib")]
    GiB,
    /// only megabytes without smart-unit
    #[serde(rename = "mb")]
    MB,
    /// only mebibytes without smart-unit
    #[serde(rename = "mib")]
    MiB,
}

impl ByteFormat {
    /// Return the content width (without unit suffix) needed to display values in this format.
    #[must_use]
    pub fn width(self) -> usize {
        use ByteFormat::{Binary, Bytes, MB, MiB};
        match self {
            Binary => 11,
            Bytes | MB | MiB => 12,
            _ => 10,
        }
    }
    /// Return the full width (value plus unit and separator) used by this format.
    #[must_use]
    pub fn total_width(self) -> usize {
        use ByteFormat::{Binary, Bytes, GB, GiB, MB, Metric, MiB};
        const THE_SPACE_BETWEEN_UNIT_AND_NUMBER: usize = 1;

        self.width()
            + match self {
                Binary | MiB | GiB => 3,
                Metric | MB | GB => 2,
                Bytes => 1,
            }
            + THE_SPACE_BETWEEN_UNIT_AND_NUMBER
    }
    /// Create a display adapter for `bytes` using this format.
    #[must_use]
    pub fn display(self, bytes: u128) -> impl fmt::Display {
        ByteFormatDisplay {
            format: self,
            bytes,
        }
    }
}

/// A lightweight display adapter created by [`ByteFormat::display`].
struct ByteFormatDisplay {
    format: ByteFormat,
    bytes: u128,
}

impl fmt::Display for ByteFormatDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        use ByteFormat::{Binary, Bytes, GB, GiB, MB, Metric, MiB};

        if self.format == Bytes {
            return write!(f, "{} b", self.bytes);
        }
        let Some(bytes) = Byte::from_u128(self.bytes) else {
            return write!(f, "{} b", self.bytes);
        };
        let adjusted = match self.format {
            Bytes => unreachable!("handled above"),
            Binary => bytes.get_appropriate_unit(UnitType::Binary),
            Metric => bytes.get_appropriate_unit(UnitType::Decimal),
            GB => bytes.get_adjusted_unit(Unit::GB),
            GiB => bytes.get_adjusted_unit(Unit::GiB),
            MB => bytes.get_adjusted_unit(Unit::MB),
            MiB => bytes.get_adjusted_unit(Unit::MiB),
        };
        let b = format!("{adjusted:.2}");
        let mut splits = b.split(' ');
        match (splits.next(), splits.next()) {
            (Some(bytes), Some(unit)) => write!(
                f,
                "{} {:>unit_width$}",
                bytes,
                unit,
                unit_width = match self.format {
                    Binary => 3,
                    _ => 2,
                }
            ),
            _ => f.write_str(&b),
        }
    }
}

/// Throttle access to an optional `io::Write` to the specified `Duration`
#[derive(Debug)]
pub(crate) struct Throttle {
    trigger: Arc<AtomicBool>,
}

impl Throttle {
    /// Create a new throttle that allows updates at most once per `duration`.
    ///
    /// If `initial_sleep` is set, the first update is delayed by that amount.
    pub(crate) fn new(duration: Duration, initial_sleep: Option<Duration>) -> Self {
        let instance = Self {
            trigger: Arc::default(),
        };

        let trigger = Arc::downgrade(&instance.trigger);
        std::thread::spawn(move || {
            if let Some(duration) = initial_sleep {
                std::thread::sleep(duration);
            }
            while let Some(t) = trigger.upgrade() {
                t.store(true, Ordering::Relaxed);
                std::thread::sleep(duration);
            }
        });

        instance
    }

    #[cfg(test)]
    pub(crate) fn without_ticks() -> Self {
        Self {
            trigger: Arc::default(),
        }
    }

    /// Return `true` if we are not currently throttled.
    pub(crate) fn can_update(&self) -> bool {
        self.trigger.swap(false, Ordering::Relaxed)
    }
}

/// Gitignore-style patterns, read from files, which exclude entries from a traversal.
///
/// Patterns are matched against the path `dua` reports for an entry: normally relative to its
/// effective working directory, or relative to an input root outside that directory. So `target/`
/// excludes directories named `target` at any depth, while `/target/` excludes only `target` at
/// the traversal root of that relative path, exactly like a `.gitignore` at the top of a repository.
///
/// Matching is case-sensitive on every platform so that the same pattern file produces the same
/// report everywhere.
#[derive(Clone, Debug)]
pub struct IgnorePatterns {
    search: gix::ignore::Search,
}

impl IgnorePatterns {
    /// Read gitignore-style patterns from each file in `files`, in the given order.
    ///
    /// The usual `.gitignore` precedence applies: within a file the last matching line wins, and
    /// files listed later win over files listed earlier. Reading a file that does not exist, or
    /// that cannot be read, is an error - a silently empty pattern set would quietly report sizes
    /// the caller did not ask for.
    pub fn from_files(files: &[PathBuf]) -> anyhow::Result<Option<Self>> {
        let mut search = gix::ignore::Search::default();
        for file in files {
            let buf = std::fs::read(file).with_context(|| {
                format!("Failed to read ignore patterns from {}", file.display())
            })?;
            search.add_patterns_buffer(
                &buf,
                file.clone(),
                None,
                gix::ignore::search::Ignore::default(),
            );
        }
        let pattern_count = search
            .patterns
            .iter()
            .map(|list| list.patterns.len())
            .sum::<usize>();
        Ok(if pattern_count != 0 {
            log::info!(
                "Loaded {pattern_count} ignore pattern(s) from {file_count} file(s)",
                file_count = files.len()
            );
            Some(Self { search })
        } else {
            None
        })
    }

    /// Return `true` if `relative_path` is excluded, with `is_dir` telling directories from files
    /// so that patterns ending in `/` only match directories.
    ///
    /// Note that callers are expected to stop descending into excluded directories, which also
    /// means a negated pattern cannot bring back an entry below an excluded directory - the same
    /// restriction Git has.
    #[must_use]
    pub fn is_excluded(&self, relative_path: &Path, is_dir: bool) -> bool {
        if relative_path.as_os_str().is_empty() {
            return false;
        }
        // Match on the OS string's encoded bytes (WTF-8 on Windows, the raw bytes on
        // Unix), which can represent lone surrogates without panicking. That way,
        // wildcard or suffix patterns that don't spell out an invalid code unit still
        // match filenames that are not valid UTF-8, which NTFS permits on Windows.
        let relative_path = gix::path::to_unix_separators_on_windows(bstr::BStr::new(
            relative_path.as_os_str().as_encoded_bytes(),
        ));
        self.search
            .pattern_matching_relative_path(
                relative_path.as_ref(),
                Some(is_dir),
                gix::ignore::glob::pattern::Case::Sensitive,
            )
            .is_some_and(|match_| !match_.pattern.is_negative())
    }

    /// Return `true` if the input `path` is excluded, resolving it the way the traversal does.
    /// These are made relative to `cwd`.
    ///
    /// Input paths that are excluded are best dropped before the walk starts, or they would be
    /// reported as being empty rather than not reported at all.
    #[must_use]
    pub fn excludes_input_path(&self, path: &Path, cwd: &Path) -> bool {
        pattern_relative_path(path, cwd, path)
            .is_some_and(|relative_path| self.is_excluded(relative_path, path.is_dir()))
    }
}

/// Configures a filesystem walk, including output and formatting options.
#[derive(Clone)]
pub struct WalkOptions {
    /// The amount of filesystem worker threads to use.
    pub threads: usize,
    /// If `true`, count every hard-link occurrence independently.
    pub count_hard_links: bool,
    /// If `true`, use apparent size (`metadata.len()`), not allocated blocks on disk.
    pub apparent_size: bool,
    /// If `false`, traversal is constrained to the root filesystem/device.
    pub cross_filesystems: bool,
    /// Canonicalized directories to skip from traversal.
    pub ignore_dirs: BTreeSet<PathBuf>,
    /// Gitignore-style patterns whose matches are left out of the traversal entirely.
    /// `None` if no pattern was configured.
    pub ignore_patterns: Option<IgnorePatterns>,
    /// The directory the traversal logically runs in, replacing the process working
    /// directory as the base that ignore patterns and relative paths are matched
    /// against. Set when a sole input directory cannot be entered with `set_current_dir`,
    /// for example beyond `MAX_PATH` on Windows.
    /// `None` uses the process working directory.
    pub base_dir: Option<PathBuf>,
    /// Platform-specific metadata requested during traversal.
    pub metadata_options: crate::TraversalOptions,
}

/// Tells whether an entry found under the root with the given index is left out of the traversal.
type ExcludeEntry = Arc<dyn Fn(usize, &walk::Entry) -> bool + Send + Sync>;

#[cfg(any(windows, target_os = "macos"))]
type IndexedRoot = (usize, Result<walk::Entry, walk::Error>);
#[cfg(not(any(windows, target_os = "macos")))]
type IndexedRoot = (usize, PathBuf);

/// A root prepared for a filesystem walk.
pub(crate) struct WalkRoot {
    /// Index used to associate emitted events with the original input path.
    pub index: usize,
    /// Path at which to start walking.
    pub path: PathBuf,
    /// Entry already collected while enumerating this root, if available.
    #[cfg(any(windows, target_os = "macos"))]
    pub entry: Option<walk::Entry>,
    /// Most specific original input root containing `path`, used as the ignore-pattern base.
    /// Choosing the longest containing root preserves the right base when input roots overlap and
    /// `path` is a subtree being refreshed.
    ///
    /// This is usually `path`, but can be a parent directory if this is the root for an
    /// interactive refresh.
    pub pattern_root: Option<PathBuf>,
    /// Device containing the root, used to constrain cross-filesystem walks.
    /// It's `0` if it couldn't be obtained or if `cross_filesystem` is `true`.
    pub device_id: u64,
}

impl WalkOptions {
    /// Return whether `path`, resolved relative to `cwd`, names an ignored directory.
    #[must_use]
    pub fn is_ignored_directory(&self, path: &Path, cwd: &Path) -> bool {
        ignore_directory(path, &self.ignore_dirs, cwd)
    }

    pub(crate) fn walk_from_paths(
        &self,
        roots: Vec<WalkRoot>,
        skip_root: bool,
        order: walk::Order,
        control: Option<walk::Control>,
    ) -> (
        walk::MultiWalk,
        impl Fn(usize, &walk::Entry) -> bool + use<>,
    ) {
        let (indexed_roots, descend, is_excluded) =
            self.prepare_roots(roots, false, control.as_ref());
        let descend = move |root_idx, entry: &walk::Entry| descend(root_idx, entry);
        let builder = walk::MultiWalk::prepare(self.threads, order, self.metadata_options);
        let builder = if let Some(control) = control {
            builder.with_control(control)
        } else {
            builder
        };
        #[cfg(any(windows, target_os = "macos"))]
        let walk = builder.start_entries(indexed_roots, descend);
        #[cfg(not(any(windows, target_os = "macos")))]
        let walk = builder.start_paths(indexed_roots, descend);

        let include = move |root_idx, entry: &walk::Entry| {
            (!skip_root || entry.depth > 0) && !is_excluded(root_idx, entry)
        };
        (walk, include)
    }

    /// Visit entry batches where metadata is collected, applying the ordinary exclusion rules.
    pub(crate) fn visit_from_paths(
        &self,
        roots: Vec<WalkRoot>,
        skip_root: bool,
        filter_root_children: bool,
        order: walk::Order,
        control: Option<walk::Control>,
        visit: impl Fn(usize, usize, Vec<Result<walk::Entry, walk::Error>>) + Send + Sync + 'static,
    ) -> walk::MultiWalk {
        let (indexed_roots, descend, is_excluded) =
            self.prepare_roots(roots, filter_root_children, control.as_ref());
        let descend = move |root_idx, entry: &walk::Entry| descend(root_idx, entry);
        let builder = walk::MultiWalk::prepare(self.threads, order, self.metadata_options)
            .visit_batches(move |worker_idx, root_idx, mut entries| {
                entries.retain(|entry| match entry {
                    Ok(entry) => (!skip_root || entry.depth > 0) && !is_excluded(root_idx, entry),
                    Err(_) => true,
                });
                if !entries.is_empty() {
                    visit(worker_idx, root_idx, entries);
                }
            });
        let builder = if let Some(control) = control {
            builder.with_control(control)
        } else {
            builder
        };
        #[cfg(any(windows, target_os = "macos"))]
        {
            builder.start_entries(indexed_roots, descend)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            builder.start_paths(indexed_roots, descend)
        }
    }

    /// Share root, device, and pattern preparation between streamed and reduced walks.
    fn prepare_roots(
        &self,
        roots: Vec<WalkRoot>,
        filter_root_children: bool,
        control: Option<&walk::Control>,
    ) -> (Vec<IndexedRoot>, ExcludeEntry, ExcludeEntry) {
        let filtered_root = match roots.as_slice() {
            [root] if filter_root_children => Some(root),
            _ => None,
        };
        let filtered_root_index = filtered_root.map(|root| root.index);
        // Resolve the directory once so visibility and descent use the same set of child names.
        let ignored_root_children = filtered_root
            .filter(|_| !self.ignore_dirs.is_empty())
            .and_then(|root| {
                let activity = control.and_then(walk::Control::activity);
                if control
                    .is_some_and(|control| activity.is_none() || control.is_excluded(&root.path))
                {
                    return None;
                }
                gix::path::realpath(&root.path).ok()
            })
            .map_or_else(HashSet::new, |directory| {
                self.ignore_dirs
                    .iter()
                    .filter(|path| path.parent() == Some(directory.as_path()))
                    .filter_map(|path| path.file_name().map(ToOwned::to_owned))
                    .collect()
            });
        let num_roots = roots
            .iter()
            .map(|root| root.index)
            .max()
            .map_or(0, |idx| idx + 1);
        let path_count = roots.len();
        let (device_ids, root_paths, indexed_roots) = roots.into_iter().fold(
            (
                vec![0; num_roots],
                vec![None; num_roots],
                Vec::with_capacity(path_count),
            ),
            |(mut device_ids, mut root_paths, mut indexed_roots), root| {
                device_ids[root.index] = root.device_id;
                root_paths[root.index] = root.pattern_root;
                #[cfg(any(windows, target_os = "macos"))]
                if let Some(entry) = root.entry {
                    indexed_roots.push((root.index, Ok(entry)));
                } else {
                    let activity = control.and_then(walk::Control::activity);
                    if control.is_none_or(|control| {
                        activity.is_some() && !control.is_excluded(&root.path)
                    }) {
                        let entry = walk::Entry::from_path(&root.path, self.metadata_options);
                        indexed_roots.push((root.index, entry));
                    }
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                indexed_roots.push((root.index, root.path));
                (device_ids, root_paths, indexed_roots)
            },
        );
        let ignore_dirs = self.ignore_dirs.clone();
        let ignored_basenames = ignored_directory_basenames(&ignore_dirs);
        // `base_dir` lets ignore patterns use the input directory when `set_current_dir` fails.
        let cwd = self
            .base_dir
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let cross_filesystems = self.cross_filesystems;
        let on_root_filesystem = Arc::new(move |root_idx: usize, entry: &walk::Entry| {
            cross_filesystems
                || entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.as_ref().ok())
                    .is_none_or(|metadata| crossdev::is_same_device(device_ids[root_idx], metadata))
        });

        // Excluding an entry means pruning it from the walk *and* from the emitted events, so the
        // predicate is shared between the two. It short-circuits on the pattern set being empty to
        // keep the common case free of the path building it would otherwise do per entry.
        let is_excluded: ExcludeEntry = {
            let patterns = self.ignore_patterns.clone();
            let cwd = cwd.clone();
            let on_root_filesystem = Arc::clone(&on_root_filesystem);
            Arc::new(move |root_idx: usize, entry: &walk::Entry| {
                if filtered_root_index == Some(root_idx)
                    && entry.depth == 1
                    && (entry.file_type.is_symlink()
                        || ignored_root_children.contains(&entry.file_name)
                        || !on_root_filesystem(root_idx, entry))
                {
                    return true;
                }
                let Some((patterns, pattern_root)) =
                    patterns.as_ref().zip(root_paths[root_idx].as_deref())
                else {
                    return false;
                };
                let path = entry.path();
                pattern_relative_path(&path, &cwd, pattern_root).is_some_and(|relative_path| {
                    patterns.is_excluded(relative_path, entry.file_type.is_dir())
                })
            })
        };
        let is_excluded_while_walking = Arc::clone(&is_excluded);
        let descend: ExcludeEntry = Arc::new(move |root_idx: usize, entry: &walk::Entry| {
            on_root_filesystem(root_idx, entry)
                && (entry.depth == 0
                    || !ignore_directory_entry(entry, &ignored_basenames, |path| {
                        ignore_directory(path, &ignore_dirs, &cwd)
                    }))
                && !is_excluded_while_walking(root_idx, entry)
        });

        (indexed_roots, descend, is_excluded)
    }
}

/// Information we gather during a filesystem walk
#[derive(Default)]
pub struct WalkResult {
    /// The amount of `io::errors` we encountered. Can happen when fetching meta-data, or when reading the directory contents.
    pub num_errors: u64,
}

impl WalkResult {
    /// Convert traversal result into a process exit code.
    ///
    /// Returns `0` if no I/O errors occurred, otherwise `1`.
    #[must_use]
    pub fn to_exit_code(&self) -> i32 {
        i32::from(self.num_errors > 0)
    }
}

/// Canonicalize user-provided ignore directory paths.
///
/// Non-canonicalizable paths are ignored.
pub fn canonicalize_ignore_dirs(ignore_dirs: &[PathBuf]) -> BTreeSet<PathBuf> {
    let dirs = ignore_dirs
        .iter()
        .map(gix::path::realpath)
        .filter_map(Result::ok)
        .collect();
    log::info!("Ignoring canonicalized {dirs:?}");
    dirs
}

/// Use a shorter path for filesystem access when the process is already in `cwd`.
#[must_use]
pub fn path_for_access<'a>(path: &'a Path, cwd: Option<&Path>) -> &'a Path {
    let Some(relative) = cwd.and_then(|cwd| path.strip_prefix(cwd).ok()) else {
        return path;
    };
    if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    }
}

/// Return the path that ignore patterns are matched against, or `None` if there is none.
///
/// `dua` reports entries by their path relative to the current directory `cwd` - it even changes into
/// the directory it was given, if it was given exactly one - so that is what patterns should see.
/// Roots outside via `traversal_root` of the current directory have no such path, and fall back to
/// being relative to the root they were found under.
pub(crate) fn pattern_relative_path<'a>(
    path: &'a Path,
    cwd: &Path,
    traversal_root: &Path,
) -> Option<&'a Path> {
    if path.is_relative() {
        return Some(path.strip_prefix(".").unwrap_or(path));
    }
    path.strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(traversal_root))
        .ok()
}

fn ignore_directory(path: &Path, ignore_dirs: &BTreeSet<PathBuf>, cwd: &Path) -> bool {
    if ignore_dirs.is_empty() {
        return false;
    }
    let path = gix::path::realpath_opts(path, cwd, 32);
    path.is_ok_and(|path| {
        let ignored = ignore_dirs.contains(&path);
        if ignored {
            log::debug!("Ignored {}", path.display());
        }
        ignored
    })
}

fn ignored_directory_basenames(ignore_dirs: &BTreeSet<PathBuf>) -> HashSet<OsString> {
    ignore_dirs
        .iter()
        .filter_map(|path| path.file_name().map(ToOwned::to_owned))
        .collect()
}

fn ignore_directory_entry(
    entry: &walk::Entry,
    ignored_basenames: &HashSet<OsString>,
    matches_path: impl FnOnce(&Path) -> bool,
) -> bool {
    // The walker never descends into symlinks, so resolving an entry's ancestors cannot change
    // its final directory name. Only plausible matches need a full path resolution.
    ignored_basenames.contains(&entry.file_name) && matches_path(&entry.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_ignore_checks_skip_unrelated_entry_names() {
        let root = tempfile::tempdir().unwrap();
        let keep = root.path().join("keep");
        let ignored = root.path().join("ignored");
        std::fs::create_dir(&keep).unwrap();
        std::fs::create_dir(&ignored).unwrap();
        let entry = walk::Entry::from_path(&keep, crate::TraversalOptions::default()).unwrap();
        let ignore_dirs = canonicalize_ignore_dirs(&[ignored]);
        let ignored_basenames = ignored_directory_basenames(&ignore_dirs);
        let resolutions = std::cell::Cell::new(0);

        assert!(!ignore_directory_entry(
            &entry,
            &ignored_basenames,
            |path| {
                resolutions.set(resolutions.get() + 1);
                ignore_directory(path, &ignore_dirs, root.path())
            }
        ));
        assert_eq!(
            resolutions.get(),
            0,
            "an unrelated directory name should not resolve every ancestor for ignore matching"
        );
    }

    #[test]
    fn directory_ignore_checks_resolve_matching_names() {
        let root = tempfile::tempdir().unwrap();
        let ignored = root.path().join("ignored");
        let same_name = root.path().join("other/ignored");
        std::fs::create_dir(&ignored).unwrap();
        std::fs::create_dir_all(&same_name).unwrap();
        let ignore_dirs = canonicalize_ignore_dirs(std::slice::from_ref(&ignored));
        let ignored_basenames = ignored_directory_basenames(&ignore_dirs);

        for (path, expected) in [(ignored, true), (same_name, false)] {
            let entry = walk::Entry::from_path(&path, crate::TraversalOptions::default()).unwrap();
            let resolutions = std::cell::Cell::new(0);
            assert_eq!(
                ignore_directory_entry(&entry, &ignored_basenames, |path| {
                    resolutions.set(resolutions.get() + 1);
                    ignore_directory(path, &ignore_dirs, root.path())
                }),
                expected
            );
            assert_eq!(
                resolutions.get(),
                1,
                "matching names still need the complete path comparison"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_ignore_checks_preserve_symlinked_ancestors() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let ignored = real.join("ignored");
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::create_dir_all(real.join("other/ignored")).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let ignore_dirs = canonicalize_ignore_dirs(&[ignored]);
        let ignored_basenames = ignored_directory_basenames(&ignore_dirs);

        for (path, expected) in [
            (alias.join("ignored"), true),
            (alias.join("other/ignored"), false),
        ] {
            let entry = walk::Entry::from_path(&path, crate::TraversalOptions::default()).unwrap();
            assert_eq!(
                ignore_directory_entry(&entry, &ignored_basenames, |path| {
                    ignore_directory(path, &ignore_dirs, root.path())
                }),
                expected
            );
        }

        let renamed_link = root.path().join("renamed-link");
        std::os::unix::fs::symlink(real.join("ignored"), &renamed_link).unwrap();
        assert!(
            ignore_directory(&renamed_link, &ignore_dirs, root.path()),
            "arbitrary path queries must still resolve symlinks with a different final name"
        );
    }

    #[test]
    fn every_byte_format_handles_the_maximum_snapshot_size() {
        for format in [
            ByteFormat::Metric,
            ByteFormat::Binary,
            ByteFormat::Bytes,
            ByteFormat::GB,
            ByteFormat::GiB,
            ByteFormat::MB,
            ByteFormat::MiB,
        ] {
            assert_eq!(
                format.display(u128::MAX).to_string(),
                format!("{} b", u128::MAX)
            );
        }
    }

    #[test]
    fn walk_options_identify_ignored_directories() {
        let cwd = std::env::current_dir().unwrap();
        let mut options = WalkOptions {
            threads: 1,
            count_hard_links: false,
            apparent_size: false,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::new(),
            ignore_patterns: None,
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        };
        #[cfg(unix)]
        let mut parameters = vec![
            ("/usr", vec!["/usr"], true),
            ("/usr/local", vec!["/usr"], false),
            ("/smth", vec!["/usr"], false),
            ("/usr/local/..", vec!["/usr/local/.."], true),
            ("/usr", vec!["/usr/local/.."], true),
            ("/usr/local/share/../..", vec!["/usr"], true),
        ];

        #[cfg(windows)]
        let mut parameters = vec![
            ("C:\\Windows", vec!["C:\\Windows"], true),
            ("C:\\Windows\\System", vec!["C:\\Windows"], false),
            ("C:\\Smth", vec!["C:\\Windows"], false),
            (
                "C:\\Windows\\System\\..",
                vec!["C:\\Windows\\System\\.."],
                true,
            ),
            ("C:\\Windows", vec!["C:\\Windows\\System\\.."], true),
            (
                "C:\\Windows\\System\\Speech\\..\\..",
                vec!["C:\\Windows"],
                true,
            ),
        ];

        parameters.extend([
            ("src", vec![], false),
            ("src", vec!["src"], true),
            ("src/interactive", vec!["src"], false),
            ("src/interactive/..", vec!["src"], true),
        ]);

        for (path, ignore_dirs, expected_result) in parameters {
            options.ignore_dirs = canonicalize_ignore_dirs(
                &ignore_dirs.into_iter().map(Into::into).collect::<Vec<_>>(),
            );
            assert_eq!(
                options.is_ignored_directory(path.as_ref(), &cwd),
                expected_result,
                "result='{expected_result}' for path='{path}' and ignore_dir='{:?}' ",
                options.ignore_dirs
            );
        }
    }

    #[test]
    fn explicitly_selected_ignored_root_is_traversed() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let options = WalkOptions {
            threads: 2,
            count_hard_links: false,
            apparent_size: false,
            cross_filesystems: true,
            ignore_dirs: canonicalize_ignore_dirs(&[root.path().to_owned()]),
            ignore_patterns: None,
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        };

        let paths = walk_entries(
            &options,
            vec![WalkRoot {
                index: 0,
                pattern_root: None,
                path: root.path().to_owned(),
                #[cfg(any(windows, target_os = "macos"))]
                entry: None,
                device_id: crossdev::init(root.path()).unwrap(),
            }],
        )
        .into_iter()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();

        assert!(paths.contains(&child));
    }

    #[test]
    fn ignore_patterns_use_gitignore_semantics() {
        let patterns = patterns_from(
            "# a comment, and the blank line below, match nothing\n\
             \n\
             *.log\n\
             !keep.log\n\
             build/\n\
             /anchored\n\
             **/node_modules/\n",
        );

        for (path, is_dir, expected) in [
            ("debug.log", false, true),
            ("nested/debug.log", false, true),
            ("keep.log", false, false),
            ("build", true, true),
            // A trailing '/' in a pattern only ever matches directories.
            ("build", false, false),
            ("anchored", true, true),
            ("nested/anchored", true, false),
            ("nested/deeply/node_modules", true, true),
            ("src", true, false),
            ("", true, false),
        ] {
            assert_eq!(
                patterns.is_excluded(Path::new(path), is_dir),
                expected,
                "expected is_excluded({path:?}, is_dir={is_dir}) to be {expected}"
            );
        }
    }

    /// NTFS allows filenames that are not valid UTF-16, e.g. with unpaired surrogates.
    /// Matching happens on the name's encoded bytes, so patterns that don't spell out
    /// the invalid code unit still match, and none of this can panic.
    #[cfg(windows)]
    #[test]
    fn ignore_patterns_tolerate_non_utf8_names() {
        use std::os::windows::ffi::OsStringExt as _;

        let mut name: Vec<u16> = "lone".encode_utf16().collect();
        name.push(0xD800);
        name.extend(".txt".encode_utf16());
        let name = std::ffi::OsString::from_wide(&name);

        assert!(
            patterns_from("*.txt\n").is_excluded(Path::new(&name), false),
            "a wildcard pattern matches the encoded bytes of a name that is not valid UTF-8"
        );
        assert!(
            !patterns_from("*.zzz\n").is_excluded(Path::new(&name), false),
            "a pattern that doesn't match still doesn't exclude it"
        );
    }

    #[test]
    fn later_ignore_files_win_over_earlier_ones() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        std::fs::write(&first, "*.tmp\n").unwrap();
        std::fs::write(&second, "!important.tmp\n").unwrap();

        let patterns = IgnorePatterns::from_files(&[first, second])
            .unwrap()
            .unwrap();

        assert!(patterns.is_excluded(Path::new("scratch.tmp"), false));
        assert!(
            !patterns.is_excluded(Path::new("important.tmp"), false),
            "the negation in the second file overrides the first file"
        );
    }

    #[test]
    fn unreadable_ignore_files_are_an_error() {
        let err = IgnorePatterns::from_files(&[PathBuf::from("does-not-exist")])
            .expect_err("a missing pattern file must not be silently skipped");
        assert!(err.to_string().contains("does-not-exist"));
    }

    #[test]
    fn empty_ignore_files_produce_none() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "# comment only\n").unwrap();
        assert!(
            IgnorePatterns::from_files(&[file.path().to_owned()])
                .unwrap()
                .is_none(),
            "no patterns means no need to match anything"
        );
    }

    #[test]
    fn matching_entries_are_pruned_from_the_walk() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["keep", "build", "keep/node_modules"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        for file in [
            "keep/main.rs",
            "keep/debug.log",
            "build/artifact",
            "keep/node_modules/dep",
        ] {
            std::fs::write(root.path().join(file), b"x").unwrap();
        }

        assert_eq!(
            walk_with_patterns(root.path(), "*.log\n**/node_modules/\n"),
            [
                PathBuf::new(),
                PathBuf::from("build"),
                PathBuf::from("build/artifact"),
                PathBuf::from("keep"),
                PathBuf::from("keep/main.rs"),
            ],
            "excluded directories are pruned along with everything below them, \
             and excluded files never show up"
        );
    }

    #[test]
    fn patterns_match_the_path_dua_reports() {
        let here = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let (cwd, outside) = (here.path(), elsewhere.path());

        for dir in ["target", "nested", "nested/target"] {
            std::fs::create_dir_all(here.path().join(dir)).unwrap();
        }
        assert_eq!(
            walk_with_patterns(here.path(), "/target/\n"),
            [
                PathBuf::new(),
                PathBuf::from("nested"),
                PathBuf::from("nested/target"),
            ],
            "an anchored pattern excludes only the top-level target"
        );

        // Several inputs below the current directory also keep their reported path.
        let (entry, root) = (cwd.join("a").join("b"), cwd.join("a"));
        let reported = Path::new("a").join("b");
        assert_eq!(
            pattern_relative_path(&entry, cwd, &root),
            Some(reported.as_path())
        );

        // Inputs elsewhere have no path relative to the current directory, so they fall back to
        // being relative to the input they were found under.
        let entry = outside.join("syslog");
        assert_eq!(
            pattern_relative_path(&entry, cwd, outside),
            Some(Path::new("syslog"))
        );

        // Such an input is empty relative to itself, and so never matches a pattern.
        assert_eq!(
            pattern_relative_path(outside, cwd, outside),
            Some(Path::new(""))
        );
        assert!(!patterns_from("*\n").is_excluded(Path::new(""), true));
    }

    #[test]
    fn subtree_walk_keeps_the_original_pattern_root() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("secret"), []).unwrap();
        std::fs::write(nested.join("visible"), []).unwrap();
        let options = WalkOptions {
            threads: 1,
            count_hard_links: false,
            apparent_size: false,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::default(),
            ignore_patterns: Some(patterns_from("nested/secret\n")),
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        };

        let paths = walk_entries(
            &options,
            vec![WalkRoot {
                index: 0,
                path: nested,
                #[cfg(any(windows, target_os = "macos"))]
                entry: None,
                pattern_root: Some(root.path().to_owned()),
                device_id: 0,
            }],
        )
        .into_iter()
        .map(|entry| entry.file_name)
        .collect::<Vec<_>>();

        assert!(!paths.iter().any(|path| path == "secret"));
        assert!(paths.iter().any(|path| path == "visible"));
    }

    /// A directory that cannot be entered is expanded into absolute inputs, with
    /// `base_dir` recording where those inputs came from. Entries found under them
    /// must still match ignore patterns relative to that directory, exactly as they
    /// would had changing into it succeeded - otherwise patterns like `sub/ignored`
    /// stop excluding anything below the expanded roots.
    #[test]
    fn base_dir_anchors_ignore_patterns_of_expanded_roots() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("ignored.txt"), []).unwrap();
        std::fs::write(sub.join("kept.txt"), []).unwrap();
        let options = WalkOptions {
            threads: 1,
            count_hard_links: false,
            apparent_size: false,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::default(),
            ignore_patterns: Some(patterns_from("sub/ignored.txt\n")),
            base_dir: Some(root.path().to_owned()),
            metadata_options: crate::TraversalOptions::default(),
        };

        let names = walk_entries(
            &options,
            vec![WalkRoot {
                index: 0,
                // Walkers derive the pattern root from the input path itself, but
                // `base_dir` takes precedence in matching.
                pattern_root: Some(sub.clone()),
                path: sub,
                #[cfg(any(windows, target_os = "macos"))]
                entry: None,
                device_id: 0,
            }],
        )
        .into_iter()
        .map(|entry| entry.file_name)
        .collect::<Vec<_>>();

        assert!(!names.iter().any(|name| name == "ignored.txt"));
        assert!(names.iter().any(|name| name == "kept.txt"));
    }

    #[test]
    fn excluded_input_paths_are_dropped_before_the_walk() {
        // Relies on the crate directory being current, like `test_ignore_directories` above.
        let patterns = patterns_from("src/\n*.toml\n");
        let cwd = std::env::current_dir().unwrap();

        assert!(
            patterns.excludes_input_path(Path::new("src"), &cwd),
            "a directory pattern matches a directory given as input"
        );
        assert!(patterns.excludes_input_path(Path::new("Cargo.toml"), &cwd));
        assert!(!patterns.excludes_input_path(Path::new("README.md"), &cwd));
    }

    fn patterns_from(contents: &str) -> IgnorePatterns {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), contents).unwrap();
        IgnorePatterns::from_files(&[file.path().to_owned()])
            .unwrap()
            .unwrap()
    }

    fn walk_entries(options: &WalkOptions, roots: Vec<WalkRoot>) -> Vec<walk::Entry> {
        let (mut walk, include) =
            options.walk_from_paths(roots, false, walk::Order::Completion, None);
        let mut accepted = Vec::new();
        while let Some((root_idx, batch)) = walk.recv(None).unwrap() {
            match batch {
                walk::RootEvent::Entries(entries) => accepted.extend(
                    entries
                        .into_iter()
                        .map(Result::unwrap)
                        .filter(|entry| include(root_idx, entry)),
                ),
                walk::RootEvent::Finished => {}
                walk::RootEvent::WorkerFailed(error) => panic!("worker failed: {error}"),
            }
        }
        accepted
    }

    fn walk_with_patterns(root: &Path, contents: &str) -> Vec<PathBuf> {
        let options = WalkOptions {
            threads: 2,
            count_hard_links: false,
            apparent_size: false,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::default(),
            ignore_patterns: Some(patterns_from(contents)),
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        };

        let mut paths = walk_entries(
            &options,
            vec![WalkRoot {
                index: 0,
                pattern_root: Some(root.to_owned()),
                path: root.to_owned(),
                #[cfg(any(windows, target_os = "macos"))]
                entry: None,
                device_id: crossdev::init(root).unwrap(),
            }],
        )
        .into_iter()
        .map(|entry| entry.path().strip_prefix(root).unwrap().to_owned())
        .collect::<Vec<_>>();
        paths.sort();
        paths
    }
}
