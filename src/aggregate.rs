use crate::{
    ByteFormat, InodeFilter, Throttle, WalkOptions, WalkResult, WalkRoot, crossdev,
    snapshot::{Replay, Snapshot},
    tree::metadata_io_error_count,
    walk::RootEvent,
};
use anyhow::{Context, Result};
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use filesize::PathExt;
use owo_colors::{AnsiColors as Color, OwoColorize};
use std::path::PathBuf;
use std::time::Duration;
use std::{io, path::Path};

use {
    crossbeam::{atomic::AtomicCell, utils::CachePadded},
    std::{
        collections::{HashMap, hash_map::Entry as MapEntry},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc::RecvTimeoutError,
        },
    },
};

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_wraps)]
fn size_on_disk(_entry: &crate::walk::Entry, metadata: &crate::walk::Metadata) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    // Linux allocation is already in the metadata; building the entry's path adds no information.
    Ok(metadata.blocks() * 512)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn size_on_disk(entry: &crate::walk::Entry, metadata: &crate::walk::Metadata) -> io::Result<u64> {
    entry.path().size_on_disk_fast(metadata)
}

#[cfg(windows)]
#[allow(clippy::unnecessary_wraps)]
fn size_on_disk(entry: &crate::walk::Entry, metadata: &crate::walk::Metadata) -> io::Result<u64> {
    Ok(if entry.file_type.is_dir() {
        0
    } else {
        metadata.allocated_size()
    })
}

const CLEAR_CURRENT_LINE: &str = "\x1b[2K\r";

/// Throttles transient traversal entry counts to an optional writer and clears the progress line.
pub(crate) struct TraversalProgress<W: io::Write> {
    writer: Option<W>,
    throttle: Throttle,
    // Only clear the line if progress was visible before as we printed it.
    visible: bool,
}

impl<W: io::Write> TraversalProgress<W> {
    pub(crate) fn new(writer: Option<W>) -> Self {
        Self {
            writer,
            throttle: Throttle::new(Duration::from_millis(100), Duration::from_secs(1).into()),
            visible: false,
        }
    }

    pub(crate) fn update(&mut self, entries: u64) {
        if self.throttle.can_update() {
            self.write(entries);
        }
    }

    fn write(&mut self, entries: u64) {
        if let Some(writer) = self.writer.as_mut() {
            write!(writer, "Enumerating {entries} items\r").ok();
            self.visible = true;
        }
    }

    pub(crate) fn clear(&mut self) {
        if self.visible {
            if let Some(writer) = self.writer.as_mut() {
                write!(writer, "{CLEAR_CURRENT_LINE}").ok();
            }
            self.visible = false;
        }
    }
}

/// Accumulated output state for one input root, retained until roots can be emitted in the
/// requested order.
struct Aggregate {
    /// Path printed for this root.
    display_path: PathBuf,
    /// Sum of the accepted entries' apparent or allocated sizes.
    bytes: u128,
    /// Number of root, entry, metadata, or size-query errors encountered.
    errors: u64,
    /// Whether the root is a file, used to distinguish file and directory output styling.
    is_file: bool,
}

/// The accounting effect of one entry.
struct EntryContribution {
    size: Option<u128>,
    errors: u64,
    is_file: Option<bool>,
}

fn entry_contribution(
    entry: Result<crate::walk::Entry, crate::walk::Error>,
    options: &WalkOptions,
    device_id: u64,
    inodes: &mut InodeFilter,
) -> EntryContribution {
    let Ok(entry) = entry else {
        return EntryContribution {
            size: None,
            errors: 1,
            is_file: None,
        };
    };
    let mut contribution = EntryContribution {
        size: Some(0),
        errors: 0,
        is_file: (entry.depth == 0).then(|| {
            entry.file_type.is_file() || entry.file_type.is_symlink() && entry.path().is_file()
        }),
    };
    contribution.size = Some(u128::from(match &entry.metadata {
        Some(Ok(metadata))
            if (options.count_hard_links || inodes.add(&entry, metadata))
                && (options.cross_filesystems || crossdev::is_same_device(device_id, metadata)) =>
        {
            if options.apparent_size {
                metadata.len()
            } else {
                #[cfg(target_os = "macos")]
                {
                    if options.metadata_options.apfs_clone_metadata {
                        inodes.allocated_size(metadata)
                    } else {
                        metadata.allocated_size()
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    size_on_disk(&entry, metadata).unwrap_or_else(|_| {
                        contribution.errors += 1;
                        0
                    })
                }
            }
        }
        Some(Ok(_)) => 0,
        Some(Err(_)) | None => {
            contribution.errors += 1;
            0
        }
    }));
    contribution
}

#[derive(Default)]
struct PartialAggregate {
    bytes: u128,
    errors: u64,
    entries: u64,
    smallest: Option<u128>,
    largest: u128,
    is_file: Option<bool>,
}

impl PartialAggregate {
    fn add(&mut self, contribution: EntryContribution) {
        self.entries += 1;
        self.errors += contribution.errors;
        if let Some(is_file) = contribution.is_file {
            self.is_file = Some(is_file);
        }
        if let Some(size) = contribution.size {
            self.bytes += size;
            self.largest = self.largest.max(size);
            self.smallest = Some(self.smallest.map_or(size, |smallest| smallest.min(size)));
        }
    }

    fn merge(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.errors += other.errors;
        self.entries += other.entries;
        self.largest = self.largest.max(other.largest);
        if let Some(size) = other.smallest {
            self.smallest = Some(self.smallest.map_or(size, |smallest| smallest.min(size)));
        }
        if let Some(is_file) = other.is_file {
            self.is_file = Some(is_file);
        }
    }
}

/// Workers update their own partials; the consumer reads a root only after it finishes.
struct ParallelAggregate {
    workers: Vec<CachePadded<Mutex<HashMap<usize, PartialAggregate>>>>,
    /// Packed worker membership per root, set once when a worker creates its first partial.
    contributors: Vec<AtomicUsize>,
    contributor_words: usize,
    inodes: Vec<CachePadded<Mutex<InodeFilter>>>,
    progress_entries: Option<AtomicCell<u64>>,
}

impl ParallelAggregate {
    const INODE_SHARDS: usize = 128;
    const WORKERS_PER_WORD: usize = usize::BITS as usize;

    fn new(options: &WalkOptions, roots: usize, report_progress: bool) -> Self {
        let threads = options.threads.max(1);
        let inode_shards = Self::INODE_SHARDS;
        #[cfg(target_os = "macos")]
        let inode_shards = if options.metadata_options.apfs_clone_metadata && !options.apparent_size
        {
            // Clones share data across distinct inodes and must use the same tracking state.
            1
        } else {
            inode_shards
        };
        let contributor_words = threads.div_ceil(Self::WORKERS_PER_WORD);
        Self {
            workers: (0..threads)
                .map(|_| CachePadded::new(Mutex::new(HashMap::new())))
                .collect(),
            contributors: (0..roots
                .checked_mul(contributor_words)
                .expect("root contributor capacity overflow"))
                .map(|_| AtomicUsize::new(0))
                .collect(),
            contributor_words,
            inodes: (0..inode_shards)
                .map(|_| CachePadded::new(Mutex::new(InodeFilter::default())))
                .collect(),
            progress_entries: report_progress.then(|| AtomicCell::new(0)),
        }
    }

    fn add_batch(
        &self,
        worker_idx: usize,
        root_idx: usize,
        entries: Vec<Result<crate::walk::Entry, crate::walk::Error>>,
        options: &WalkOptions,
        device_id: u64,
    ) {
        let mut partial = PartialAggregate::default();
        let shared_clone_tracking = self.inodes.len() == 1;
        let mut untracked = InodeFilter::default();
        for entry in entries {
            let shard = if options.count_hard_links && !shared_clone_tracking {
                None
            } else {
                entry.as_ref().ok().and_then(|entry| {
                    if shared_clone_tracking {
                        return InodeFilter::needs_tracking(entry, options).then_some(0);
                    }
                    let metadata = entry.metadata.as_ref()?.as_ref().ok()?;
                    InodeFilter::hard_link_identity(entry, metadata).map(|(dev, ino)| {
                        let identity = ino ^ dev.rotate_left(17);
                        (identity as usize) & (Self::INODE_SHARDS - 1)
                    })
                })
            };
            let contribution = if let Some(shard) = shard {
                let mut inodes = self.inodes[shard]
                    .lock()
                    .expect("inode shard is not poisoned");
                entry_contribution(entry, options, device_id, &mut inodes)
            } else {
                entry_contribution(entry, options, device_id, &mut untracked)
            };
            partial.add(contribution);
        }
        if let Some(progress_entries) = &self.progress_entries {
            progress_entries.fetch_add(partial.entries);
        }
        let mut worker = self.workers[worker_idx]
            .lock()
            .expect("worker accumulator is not poisoned");
        match worker.entry(root_idx) {
            MapEntry::Occupied(mut entry) => entry.get_mut().merge(partial),
            MapEntry::Vacant(entry) => {
                entry.insert(partial);
                let word = root_idx * self.contributor_words + worker_idx / Self::WORKERS_PER_WORD;
                self.contributors[word].fetch_or(
                    1 << (worker_idx % Self::WORKERS_PER_WORD),
                    Ordering::Relaxed,
                );
            }
        }
    }

    fn finish_root(&self, root_idx: usize) -> PartialAggregate {
        let mut result = PartialAggregate::default();
        let first_word = root_idx * self.contributor_words;
        // Root completion follows every visit, so membership is stable while its partials drain.
        for (word_idx, contributors) in self.contributors
            [first_word..first_word + self.contributor_words]
            .iter()
            .enumerate()
        {
            let mut workers = contributors.swap(0, Ordering::Relaxed);
            while workers != 0 {
                let worker_idx =
                    word_idx * Self::WORKERS_PER_WORD + workers.trailing_zeros() as usize;
                workers &= workers - 1;
                if let Some(partial) = self.workers[worker_idx]
                    .lock()
                    .expect("worker accumulator is not poisoned")
                    .remove(&root_idx)
                {
                    result.merge(partial);
                }
            }
        }
        result
    }
}

impl Aggregate {
    fn path_color(&self) -> Option<Color> {
        (!self.is_file).then_some(Color::Cyan)
    }
}

/// Aggregate the given `paths` and write information about them to `out` in a human-readable format.
/// If `compute_total` is set, it will write an additional line with the total size across all given `paths`.
/// If `sort_by_size_in_bytes` is set, we will sort all sizes (ascending) before outputting them.
pub fn aggregate(
    out: (impl io::Write, bool),
    err: Option<impl io::Write>,
    walk_options: WalkOptions,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
    paths: Vec<PathBuf>,
) -> Result<(WalkResult, Statistics)> {
    let cwd = std::env::current_dir()?;
    aggregate_inner(
        out,
        err,
        walk_options,
        compute_total,
        sort_by_size_in_bytes,
        byte_format,
        paths.into_iter().map(|display_path| {
            let path = gix::path::normalize(display_path.as_path().into(), &cwd)
                .map_or_else(|| display_path.clone(), |path| path.into_owned());
            (path, display_path, None)
        }),
    )
}

/// Aggregate bulk-enumerated directory entries without querying their paths for metadata again.
///
/// Reuses each entry's existing metadata and filesystem identity while preserving the output and
/// traversal behavior of [`aggregate`].
#[cfg(any(windows, target_os = "macos"))]
pub fn aggregate_entries(
    out: (impl io::Write, bool),
    err: Option<impl io::Write>,
    walk_options: WalkOptions,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
    entries: Vec<dua_core::Entry>,
) -> Result<(WalkResult, Statistics)> {
    aggregate_inner(
        out,
        err,
        walk_options,
        compute_total,
        sort_by_size_in_bytes,
        byte_format,
        entries.into_iter().map(|entry| {
            let path = entry.path();
            (path.clone(), path, Some(entry))
        }),
    )
}

/// Render the top-level entries of a verified traversal snapshot as an aggregate listing.
pub fn aggregate_snapshot(
    out: (impl io::Write, bool),
    snapshot: &Snapshot,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
) -> Result<WalkResult> {
    let aggregates = snapshot
        .roots
        .iter()
        .map(|&root| {
            let entry = snapshot
                .traversal
                .tree
                .entry(root)
                .context("snapshot root does not exist")?;
            let data = entry.data;
            Ok(Aggregate {
                display_path: entry.name.into_owned(),
                bytes: data.size,
                errors: metadata_io_error_count(&snapshot.traversal.tree, &[root]),
                is_file: !data.is_dir,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    write_snapshot_aggregates(
        out,
        aggregates,
        compute_total,
        sort_by_size_in_bytes,
        byte_format,
    )
}

/// Render the top-level entries of a verified snapshot replay as an aggregate listing.
pub fn aggregate_replay<R: io::Read + io::Seek>(
    out: (impl io::Write, bool),
    replay: &mut Replay<R>,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
) -> Result<WalkResult> {
    let mut aggregates: Vec<Aggregate> = Vec::new();
    replay.for_each_entry(|entry| {
        let error = u64::from(entry.data.metadata_io_error);
        if entry.depth == 0 {
            aggregates
                .try_reserve(1)
                .context("could not grow snapshot root table")?;
            aggregates.push(Aggregate {
                bytes: entry.data.size,
                is_file: !entry.data.is_dir,
                display_path: entry.name().into_owned(),
                errors: error,
            });
        } else if error != 0 {
            let root = aggregates
                .last_mut()
                .context("snapshot entry precedes its root")?;
            root.errors = root.errors.saturating_add(error);
        }
        Ok(())
    })?;
    write_snapshot_aggregates(
        out,
        aggregates,
        compute_total,
        sort_by_size_in_bytes,
        byte_format,
    )
}

fn write_snapshot_aggregates(
    out: (impl io::Write, bool),
    aggregates: Vec<Aggregate>,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
) -> Result<WalkResult> {
    let (mut out, out_supports_colors) = out;
    let output_options = (byte_format, out_supports_colors);
    let total = aggregates.iter().try_fold(0u128, |total, aggregate| {
        total
            .checked_add(aggregate.bytes)
            .context("snapshot total size overflow")
    })?;
    let num_errors = aggregates.iter().fold(0u64, |total, aggregate| {
        total.saturating_add(aggregate.errors)
    });
    let num_roots = aggregates.len();

    if sort_by_size_in_bytes {
        output_sorted(&mut out, aggregates, output_options)?;
    } else {
        for aggregate in &aggregates {
            output_colored_path(
                &mut out,
                out_supports_colors,
                &aggregate.display_path,
                aggregate.bytes,
                aggregate.errors,
                aggregate.path_color(),
                byte_format,
            )?;
        }
    }

    if num_roots > 1 && compute_total {
        output_colored_path(
            &mut out,
            out_supports_colors,
            Path::new("total"),
            total,
            num_errors,
            None,
            byte_format,
        )?;
    }
    Ok(WalkResult { num_errors })
}

fn aggregate_inner(
    out: (impl io::Write, bool),
    err: Option<impl io::Write>,
    walk_options: WalkOptions,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: ByteFormat,
    inputs: impl ExactSizeIterator<Item = (PathBuf, PathBuf, Option<crate::walk::Entry>)>,
) -> Result<(WalkResult, Statistics)> {
    let (mut out, out_supports_colors) = out;
    let output_options = (byte_format, out_supports_colors);
    let mut res = WalkResult::default();
    let mut stats = Statistics::default();
    let mut smallest_file_in_bytes = None;
    let num_roots = inputs.len();
    let mut aggregates = Vec::with_capacity(num_roots);
    let mut device_ids = vec![0; num_roots];
    let mut completed = vec![false; num_roots];
    let mut roots = Vec::with_capacity(num_roots);
    let has_ignore_patterns = walk_options.ignore_patterns.is_some();
    for (root_idx, (path, display_path, prepared_entry)) in inputs.enumerate() {
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = prepared_entry;

        aggregates.push(Aggregate {
            display_path,
            bytes: 0,
            errors: 0,
            is_file: false,
        });
        let device_id = if walk_options.cross_filesystems {
            0
        } else {
            #[cfg(target_os = "macos")]
            let root_device_id = prepared_entry
                .as_ref()
                .and_then(|entry| entry.metadata.as_ref()?.as_ref().ok())
                .map_or_else(|| crossdev::init(&path), |metadata| Ok(metadata.dev()));
            #[cfg(not(target_os = "macos"))]
            let root_device_id = crossdev::init(&path);

            let Ok(device_id) = root_device_id else {
                aggregates[root_idx].errors += 1;
                completed[root_idx] = true;
                continue;
            };
            device_id
        };
        device_ids[root_idx] = device_id;
        roots.push(WalkRoot {
            index: root_idx,
            pattern_root: has_ignore_patterns.then(|| path.clone()),
            path,
            #[cfg(any(windows, target_os = "macos"))]
            entry: prepared_entry,
            device_id,
        });
    }
    let mut progress = TraversalProgress::new(err);
    let mut next_output = 0;

    // Shared hard links and cloned data belong to the first root that reaches them.
    let parallel = Arc::new(ParallelAggregate::new(
        &walk_options,
        num_roots,
        progress.writer.is_some(),
    ));
    let worker_accumulators = Arc::clone(&parallel);
    let worker_options = walk_options.clone();
    let mut walk = walk_options.visit_from_paths(
        roots,
        false,
        false,
        crate::walk::Order::Completion,
        move |worker_idx, root_idx, entries| {
            worker_accumulators.add_batch(
                worker_idx,
                root_idx,
                entries,
                &worker_options,
                device_ids[root_idx],
            );
        },
    );
    let timeout = parallel
        .progress_entries
        .is_some()
        .then_some(Duration::from_millis(100));
    loop {
        if let Some(entries) = &parallel.progress_entries {
            progress.update(entries.load());
        }
        let (root_idx, event) = match walk.recv(timeout) {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("directory worker stopped before aggregation finished");
            }
        };
        if !matches!(event, RootEvent::Finished) {
            anyhow::bail!("directory worker stopped before aggregation finished");
        }
        let partial = parallel.finish_root(root_idx);
        let aggregate = &mut aggregates[root_idx];
        aggregate.bytes += partial.bytes;
        aggregate.errors += partial.errors;
        if let Some(is_file) = partial.is_file {
            aggregate.is_file = is_file;
        }
        stats.entries_traversed += partial.entries;
        stats.largest_file_in_bytes = stats.largest_file_in_bytes.max(partial.largest);
        if let Some(size) = partial.smallest {
            smallest_file_in_bytes =
                Some(smallest_file_in_bytes.map_or(size, |smallest: u128| smallest.min(size)));
        }
        completed[root_idx] = true;
        if !sort_by_size_in_bytes {
            output_completed(
                &mut out,
                &aggregates,
                &completed,
                &mut next_output,
                &mut progress,
                output_options,
            )?;
        }
    }

    let total = aggregates.iter().map(|aggregate| aggregate.bytes).sum();
    res.num_errors = aggregates.iter().map(|aggregate| aggregate.errors).sum();

    stats.smallest_file_in_bytes = smallest_file_in_bytes.unwrap_or_default();

    progress.clear();

    if sort_by_size_in_bytes {
        output_sorted(&mut out, aggregates, output_options)?;
    } else {
        // Be sure failed roots are also printed, as they lack a `Finished` event,
        // the traversal never starts on them.
        output_completed(
            &mut out,
            &aggregates,
            &completed,
            &mut next_output,
            &mut progress,
            output_options,
        )?;
        debug_assert_eq!(next_output, num_roots);
    }

    if num_roots > 1 && compute_total {
        output_colored_path(
            &mut out,
            out_supports_colors,
            Path::new("total"),
            total,
            res.num_errors,
            None,
            byte_format,
        )?;
    }
    Ok((res, stats))
}

/// Write the contiguous run of completed roots starting at `next_output`, preserving input order.
/// Clears a visible progress line before writing the first completed root.
fn output_completed<W: io::Write, E: io::Write>(
    out: &mut W,
    aggregates: &[Aggregate],
    completed: &[bool],
    next_output: &mut usize,
    progress: &mut TraversalProgress<E>,
    (byte_format, out_supports_colors): (ByteFormat, bool),
) -> io::Result<()> {
    let must_report_completed_path = completed.get(*next_output).copied() == Some(true);
    // Remove the transient progress line before writing permanent results to the terminal.
    if must_report_completed_path {
        progress.clear();
    }
    while completed.get(*next_output).copied() == Some(true) {
        let aggregate = &aggregates[*next_output];
        output_colored_path(
            out,
            out_supports_colors,
            &aggregate.display_path,
            aggregate.bytes,
            aggregate.errors,
            aggregate.path_color(),
            byte_format,
        )?;
        *next_output += 1;
    }
    Ok(())
}

fn output_sorted(
    out: &mut impl io::Write,
    mut aggregates: Vec<Aggregate>,
    (byte_format, out_supports_colors): (ByteFormat, bool),
) -> std::result::Result<(), io::Error> {
    aggregates.sort_by_key(|aggregate| aggregate.bytes);
    for aggregate in aggregates {
        output_colored_path(
            out,
            out_supports_colors,
            &aggregate.display_path,
            aggregate.bytes,
            aggregate.errors,
            aggregate.path_color(),
            byte_format,
        )?;
    }
    Ok(())
}

pub(crate) fn output_colored_path(
    out: &mut impl io::Write,
    out_supports_colors: bool,
    path: impl AsRef<Path>,
    num_bytes: u128,
    num_errors: u64,
    path_color: Option<Color>,
    byte_format: ByteFormat,
) -> std::result::Result<(), io::Error> {
    let size = byte_format.display(num_bytes).to_string();
    let size_width = byte_format.width();
    let path = path.as_ref();

    let errors = if num_errors != 0 {
        format!(
            "  <{num_errors} IO Error{plural_s}>",
            plural_s = if num_errors > 1 { "s" } else { "" }
        )
    } else {
        String::new()
    };

    if !out_supports_colors {
        return writeln!(out, "{size:>size_width$} {}{errors}", path.display());
    }

    let path = path
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_control() {
                '\u{FFFD}'
            } else {
                character
            }
        })
        .collect::<String>();
    let size = size.green();
    if let Some(color) = path_color {
        writeln!(out, "{size:>size_width$} {}{errors}", path.color(color))
    } else {
        writeln!(out, "{size:>size_width$} {path}{errors}")
    }
}

/// Statistics obtained during a filesystem walk
#[derive(Default, Debug)]
pub struct Statistics {
    /// The amount of entries we have seen during filesystem traversal
    pub entries_traversed: u64,
    /// The size of the smallest file encountered in bytes
    pub smallest_file_in_bytes: u128,
    /// The size of the largest file encountered in bytes
    pub largest_file_in_bytes: u128,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traverse::{EntryData, Traversal};
    use bstr::ByteSlice;

    fn byte_counts(out: &[u8]) -> Vec<u128> {
        let out = std::str::from_utf8(out).unwrap();
        out.match_indices(" b")
            .map(|(unit, _)| {
                out[..unit]
                    .chars()
                    .rev()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
                    .parse()
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn finishing_roots_does_not_wait_for_unrelated_workers() {
        for contributions in [vec![], vec![(0, 3)], vec![(0, 3), (65, 5), (65, 7)]] {
            let file = tempfile::NamedTempFile::new().unwrap();
            let options = WalkOptions {
                threads: 128,
                count_hard_links: true,
                apparent_size: true,
                cross_filesystems: true,
                ignore_dirs: std::collections::BTreeSet::default(),
                ignore_patterns: None,
                metadata_options: crate::TraversalOptions::default(),
                base_dir: None,
            };
            let parallel = Arc::new(ParallelAggregate::new(&options, 8, false));
            for &(worker, size) in &contributions {
                std::fs::write(file.path(), vec![0; size]).unwrap();
                parallel.add_batch(
                    worker,
                    7,
                    vec![crate::walk::Entry::from_path(
                        file.path(),
                        options.metadata_options,
                    )],
                    &options,
                    0,
                );
            }
            let unrelated_worker = parallel.workers[127].lock().unwrap();
            let (done_tx, done_rx) = crossbeam::channel::bounded(1);
            let consumer = Arc::clone(&parallel);
            let reader = std::thread::spawn(move || {
                done_tx.send(consumer.finish_root(7)).unwrap();
            });
            let result = done_rx.recv_timeout(Duration::from_secs(1));
            // Release the lock before asserting, so the original implementation can finish too.
            drop(unrelated_worker);
            reader.join().unwrap();
            let result = result.expect("root completion must not lock unrelated worker maps");
            assert_eq!(result.entries, contributions.len() as u64);
            assert_eq!(
                result.bytes,
                contributions
                    .iter()
                    .map(|&(_, size)| size as u128)
                    .sum::<u128>()
            );
            assert_eq!(result.errors, 0);
            assert_eq!(
                result.smallest,
                contributions.iter().map(|&(_, size)| size as u128).min()
            );
            assert_eq!(
                result.largest,
                contributions
                    .iter()
                    .map(|&(_, size)| size as u128)
                    .max()
                    .unwrap_or_default()
            );
            assert_eq!(result.is_file, (!contributions.is_empty()).then_some(true));
            assert_eq!(parallel.finish_root(7).entries, 0);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn prepared_roots_claim_hardlinks_before_parallel_descendants() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let original = tree.join("file");
        let selected_link = directory.path().join("selected-link");
        std::fs::write(&original, b"contents").unwrap();
        std::fs::hard_link(&original, &selected_link).unwrap();
        let directory_size = u128::from(std::fs::symlink_metadata(&tree).unwrap().len());
        let file_size = 8;

        for threads in [1, 4] {
            for count_hard_links in [false, true] {
                let mut out = Vec::new();
                let (result, stats) = aggregate(
                    (&mut out, false),
                    None::<Vec<u8>>,
                    WalkOptions {
                        threads,
                        count_hard_links,
                        apparent_size: true,
                        cross_filesystems: true,
                        ignore_dirs: std::collections::BTreeSet::default(),
                        ignore_patterns: None,
                        metadata_options: crate::TraversalOptions::default(),
                        base_dir: None,
                    },
                    true,
                    false,
                    ByteFormat::Bytes,
                    vec![tree.clone(), selected_link.clone()],
                )
                .unwrap();
                // The explicitly prepared file root arrives before its alias in the first
                // root's descendants, even if a filesystem worker reaches that alias quickly.
                let tree_size = directory_size + if count_hard_links { file_size } else { 0 };
                assert_eq!(
                    byte_counts(&out),
                    [tree_size, file_size, tree_size + file_size],
                    "root ownership with {threads} workers and count_hard_links={count_hard_links}"
                );
                assert_eq!(result.num_errors, 0);
                assert_eq!(stats.entries_traversed, 3);
                assert_eq!(stats.largest_file_in_bytes, directory_size.max(file_size));
                assert_eq!(
                    stats.smallest_file_in_bytes,
                    if count_hard_links {
                        directory_size.min(file_size)
                    } else {
                        0
                    }
                );
            }
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parallel_aggregation_preserves_hardlink_cycles_and_error_statistics() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::write(&first, b"file").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        let missing = directory.path().join("missing");
        let options = WalkOptions {
            threads: 4,
            count_hard_links: false,
            apparent_size: true,
            cross_filesystems: true,
            ignore_dirs: std::collections::BTreeSet::default(),
            ignore_patterns: None,
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        };
        let mut out = Vec::new();
        let (result, stats) = aggregate(
            (&mut out, false),
            None::<Vec<u8>>,
            options.clone(),
            true,
            false,
            ByteFormat::Bytes,
            vec![
                first.clone(),
                second.clone(),
                first,
                second,
                missing.clone(),
            ],
        )
        .unwrap();
        #[cfg(unix)]
        assert_eq!(byte_counts(&out), [4, 0, 4, 0, 0, 8]);
        #[cfg(windows)]
        assert_eq!(byte_counts(&out), [4, 0, 0, 0, 0, 4]);
        assert_eq!(result.num_errors, 1);
        assert_eq!(stats.entries_traversed, 5);
        assert_eq!(stats.smallest_file_in_bytes, 0);
        assert_eq!(stats.largest_file_in_bytes, 4);

        let mut no_metadata = options;
        no_metadata.metadata_options = no_metadata.metadata_options.skip_metadata();
        let (result, stats) = aggregate(
            (Vec::new(), false),
            None::<Vec<u8>>,
            no_metadata,
            false,
            true,
            ByteFormat::Bytes,
            vec![directory.path().to_owned(), missing],
        )
        .unwrap();
        assert_eq!(result.num_errors, 4);
        assert_eq!(stats.entries_traversed, 4);
        assert_eq!(stats.smallest_file_in_bytes, 0);
        assert_eq!(stats.largest_file_in_bytes, 0);
    }

    #[test]
    fn traversal_progress_writes_and_clears_one_line() {
        let mut progress = TraversalProgress::new(Some(Vec::new()));
        progress.write(42);
        progress.clear();

        assert_eq!(
            progress.writer.as_deref(),
            Some(b"Enumerating 42 items\r\x1b[2K\r".as_slice())
        );
        assert!(!progress.visible);
    }

    #[test]
    fn snapshot_aggregate_uses_stored_roots_and_errors() {
        let mut traversal = Traversal::new();
        let large = traversal.tree.add_child(
            traversal.root_index,
            "not-on-disk-large",
            EntryData {
                size: 9,
                is_dir: true,
                ..EntryData::default()
            },
        );
        traversal.tree.add_child(
            large,
            "missing",
            EntryData {
                metadata_io_error: true,
                ..EntryData::default()
            },
        );
        let small = traversal.tree.add_child(
            traversal.root_index,
            "not-on-disk-small",
            EntryData {
                size: 2,
                ..EntryData::default()
            },
        );
        let snapshot = Snapshot {
            traversal,
            roots: vec![large, small],
        };

        let mut out = Vec::new();
        let result =
            aggregate_snapshot((&mut out, false), &snapshot, true, false, ByteFormat::Bytes)
                .unwrap();
        insta::assert_snapshot!(out.as_bstr(), "stored root order, total and IO errors", @r"
                 9 b not-on-disk-large  <1 IO Error>
                 2 b not-on-disk-small
                11 b total  <1 IO Error>
        ");
        assert_eq!(result.num_errors, 1);

        let mut bytes = Vec::new();
        crate::snapshot::write(&mut bytes, &snapshot.traversal, &snapshot.roots, None).unwrap();
        let mut replay = Replay::new(std::io::Cursor::new(bytes)).unwrap();
        let mut replayed = Vec::new();
        let replayed_result = aggregate_replay(
            (&mut replayed, false),
            &mut replay,
            true,
            false,
            ByteFormat::Bytes,
        )
        .unwrap();
        assert_eq!(replayed, out);
        assert_eq!(replayed_result.num_errors, result.num_errors);

        let mut sorted = Vec::new();
        aggregate_snapshot(
            (&mut sorted, false),
            &snapshot,
            false,
            true,
            ByteFormat::Bytes,
        )
        .unwrap();
        insta::assert_snapshot!(sorted.as_bstr(), "stored roots sorted by size without total", @r"
                 2 b not-on-disk-small
                 9 b not-on-disk-large  <1 IO Error>
        ");
    }

    #[test]
    fn terminal_output_sanitizes_control_characters() {
        let mut redirected = Vec::new();
        output_colored_path(
            &mut redirected,
            false,
            "name\t\x1b[31m",
            1,
            0,
            None,
            ByteFormat::Bytes,
        )
        .unwrap();
        assert!(redirected.ends_with(b"name\t\x1b[31m\n"));

        let mut terminal = Vec::new();
        output_colored_path(
            &mut terminal,
            true,
            "name\t\x1b[31m",
            1,
            0,
            None,
            ByteFormat::Bytes,
        )
        .unwrap();
        let terminal = String::from_utf8(terminal).unwrap();
        assert!(terminal.contains("name\u{FFFD}\u{FFFD}[31m"));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn file_as_root_keeps_cached_metadata_after_removal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("prepared-file");

        for sort_by_size_in_bytes in [false, true] {
            std::fs::write(&path, b"cached metadata").unwrap();
            let expected_size = std::fs::metadata(&path).unwrap().len();
            let entry = dua_core::read_dir(directory.path(), dua_core::Options::default())
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            std::fs::remove_file(&path).unwrap();

            let mut out = Vec::new();
            let (result, statistics) = aggregate_entries(
                (&mut out, false),
                None::<Vec<u8>>,
                WalkOptions {
                    threads: 1,
                    count_hard_links: false,
                    apparent_size: true,
                    cross_filesystems: false,
                    ignore_dirs: std::collections::BTreeSet::default(),
                    ignore_patterns: None,
                    metadata_options: crate::TraversalOptions::default(),
                    base_dir: None,
                },
                false,
                sort_by_size_in_bytes,
                ByteFormat::Bytes,
                vec![entry],
            )
            .unwrap();

            assert_eq!(result.num_errors, 0);
            assert_eq!(statistics.entries_traversed, 1);
            assert_eq!(byte_counts(&out), [u128::from(expected_size)]);
            let out = String::from_utf8(out).unwrap();
            assert!(
                out.contains(&format!(" {}\n", path.display())),
                "the bulk reader must preserve the cached file type after removal; querying the \
                 path again would fail, leave `is_file` false, and incorrectly add cyan directory \
                 coloring: {out:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn overlapping_directory_roots_preserve_stat_link_count_cycles() {
        use std::os::unix::fs::MetadataExt;

        const OVERLAPPING_VISITS: u64 = 5;

        let directory = tempfile::tempdir().unwrap();
        let parent = directory.path().join("parent");
        let child = parent.join("child");
        let grandchild = child.join("grandchild");
        std::fs::create_dir_all(&grandchild).unwrap();
        let file = grandchild.join("file");
        std::fs::write(&file, b"repeated directory contents").unwrap();

        let parent_metadata = std::fs::symlink_metadata(&parent).unwrap();
        let child_metadata = std::fs::symlink_metadata(&child).unwrap();
        let grandchild_metadata = std::fs::symlink_metadata(&grandchild).unwrap();
        let file_metadata = std::fs::symlink_metadata(&file).unwrap();
        assert!(
            child_metadata.nlink() > 1,
            "expected multiple links for {child:?}, got {}",
            child_metadata.nlink()
        );
        assert!(
            grandchild_metadata.nlink() > 1,
            "expected multiple links for {grandchild:?}, got {}",
            grandchild_metadata.nlink()
        );

        let roots = vec![parent, child.clone(), child.clone(), child.clone(), child];

        for count_hard_links in [false, true] {
            let directory_visits = |metadata: &std::fs::Metadata| {
                if count_hard_links || metadata.nlink() <= 1 {
                    OVERLAPPING_VISITS
                } else {
                    OVERLAPPING_VISITS.div_ceil(metadata.nlink())
                }
            };
            let expected = u128::from(parent_metadata.len())
                + u128::from(directory_visits(&child_metadata) * child_metadata.len())
                + u128::from(directory_visits(&grandchild_metadata) * grandchild_metadata.len())
                + u128::from(OVERLAPPING_VISITS * file_metadata.len());

            let mut out = Vec::new();
            let result = aggregate(
                (&mut out, false),
                None::<Vec<u8>>,
                WalkOptions {
                    threads: 1,
                    count_hard_links,
                    apparent_size: true,
                    cross_filesystems: true,
                    ignore_dirs: std::collections::BTreeSet::default(),
                    ignore_patterns: None,
                    metadata_options: crate::TraversalOptions::default(),
                    base_dir: None,
                },
                true,
                false,
                ByteFormat::Bytes,
                roots.clone(),
            )
            .unwrap();

            assert_eq!(result.0.num_errors, 0);
            assert_eq!(
                byte_counts(&out).last().copied(),
                Some(expected),
                "overlapping directory totals with count_hard_links={count_hard_links}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn full_apfs_clones_preserve_private_forks_hard_links_and_logical_sizes() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt;

        const STAT_BLOCK_BYTES: u128 = 512;
        const RESOURCE_FORK_BYTES: usize = 4096;
        const DATA_FORK_BYTES: usize = RESOURCE_FORK_BYTES * 2;

        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let clone = directory.path().join("clone");
        let partial_clone = directory.path().join("partial-clone");
        let hard_link = directory.path().join("hard-link");
        std::fs::write(&original, vec![7; DATA_FORK_BYTES]).unwrap();
        // On Apple platforms, std::fs::copy first tries fclonefileat(2), so these become
        // copy-on-write APFS clones with distinct inodes and shared data blocks. A non-APFS
        // fallback copies the bytes instead and intentionally fails the clone-ID assertions below.
        std::fs::copy(&original, &clone).unwrap();
        std::fs::copy(&original, &partial_clone).unwrap();
        std::fs::write(clone.join("..namedfork/rsrc"), vec![5; RESOURCE_FORK_BYTES]).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial_clone)
            .unwrap()
            .write_all(&[9])
            .unwrap();
        std::fs::hard_link(&original, &hard_link).unwrap();

        let original_metadata = std::fs::metadata(&original).unwrap();
        let clone_metadata = std::fs::metadata(&clone).unwrap();
        let partial_metadata = std::fs::metadata(&partial_clone).unwrap();
        let directory_metadata = std::fs::metadata(directory.path()).unwrap();
        let allocated_size = u128::from(original_metadata.blocks()) * STAT_BLOCK_BYTES;
        let clone_allocated_size = u128::from(clone_metadata.blocks()) * STAT_BLOCK_BYTES;
        let partial_allocated_size = u128::from(partial_metadata.blocks()) * STAT_BLOCK_BYTES;
        let directory_allocated_size = u128::from(directory_metadata.blocks()) * STAT_BLOCK_BYTES;
        let clone_private_size = clone_allocated_size - allocated_size;
        let apparent_size = u128::from(original_metadata.len());
        let directory_apparent_size = u128::from(directory_metadata.len());
        assert_ne!(
            clone_private_size, 0,
            "the cloned fixture must own separately allocated resource-fork blocks"
        );

        let mut metadata_options = crate::TraversalOptions::default();
        metadata_options.apfs_clone_metadata = true;
        let directory_root = || vec![directory.path().to_owned()];
        for (case, roots, apparent_size_requested, count_hard_links, expected_total) in [
            (
                "full and partial clones retain private forks",
                directory_root(),
                false,
                false,
                directory_allocated_size
                    + allocated_size
                    + partial_allocated_size
                    + clone_private_size,
            ),
            (
                "explicit hard links remain counted",
                directory_root(),
                false,
                true,
                directory_allocated_size
                    + allocated_size * 2
                    + partial_allocated_size
                    + clone_private_size,
            ),
            (
                "logical sizes remain independent",
                directory_root(),
                true,
                false,
                directory_apparent_size + apparent_size * 3,
            ),
            (
                "logical sizes count requested hard links",
                directory_root(),
                true,
                true,
                directory_apparent_size + apparent_size * 4,
            ),
            (
                "clone-first roots preserve explicit hard links",
                vec![clone.clone(), original.clone(), hard_link],
                false,
                true,
                allocated_size * 2 + clone_private_size,
            ),
            (
                "repeated cloned roots are not distinct clone inodes",
                vec![clone.clone(), clone, original],
                false,
                false,
                clone_allocated_size * 2,
            ),
        ] {
            let mut output = Vec::new();
            let (result, _) = aggregate(
                (&mut output, false),
                None::<Vec<u8>>,
                WalkOptions {
                    threads: 2,
                    count_hard_links,
                    apparent_size: apparent_size_requested,
                    cross_filesystems: true,
                    ignore_dirs: std::collections::BTreeSet::default(),
                    ignore_patterns: None,
                    metadata_options,
                    base_dir: None,
                },
                true,
                true,
                ByteFormat::Bytes,
                roots,
            )
            .unwrap();

            assert_eq!(result.num_errors, 0, "unexpected traversal errors: {case}");
            assert_eq!(
                byte_counts(&output).last().copied(),
                Some(expected_total),
                "incorrect aggregate for {case}"
            );
        }

        let entries = dua_core::read_dir(directory.path(), metadata_options)
            .unwrap()
            .collect::<Result<Vec<_>, dua_core::Error>>()
            .unwrap();
        let mut output = Vec::new();
        let (result, _) = aggregate_entries(
            (&mut output, false),
            None::<Vec<u8>>,
            WalkOptions {
                threads: 2,
                count_hard_links: false,
                apparent_size: false,
                cross_filesystems: false,
                ignore_dirs: std::collections::BTreeSet::default(),
                ignore_patterns: None,
                metadata_options,
                base_dir: None,
            },
            true,
            true,
            ByteFormat::Bytes,
            entries,
        )
        .unwrap();

        assert_eq!(
            result.num_errors, 0,
            "prepared sibling roots should retain their cached filesystem identities"
        );
        assert_eq!(
            byte_counts(&output).last().copied(),
            Some(allocated_size + partial_allocated_size + clone_private_size),
            "prepared sibling roots should deduplicate cloned data, retain private forks, \
             and omit their parent directory"
        );
    }

    #[test]
    fn completed_roots_stream_in_input_order() {
        let aggregates = [
            Aggregate {
                display_path: "first".into(),
                bytes: 1,
                errors: 0,
                is_file: false,
            },
            Aggregate {
                display_path: "second".into(),
                bytes: 2,
                errors: 0,
                is_file: false,
            },
        ];
        let mut completed = [false, true];
        let mut next_output = 0;
        let mut progress = TraversalProgress::new(Some(Vec::new()));
        progress.visible = true;
        let mut out = Vec::new();

        output_completed(
            &mut out,
            &aggregates,
            &completed,
            &mut next_output,
            &mut progress,
            (ByteFormat::Bytes, false),
        )
        .unwrap();
        assert!(
            out.is_empty(),
            "later roots must not overtake earlier roots"
        );

        completed[0] = true;
        output_completed(
            &mut out,
            &aggregates,
            &completed,
            &mut next_output,
            &mut progress,
            (ByteFormat::Bytes, false),
        )
        .unwrap();

        insta::assert_snapshot!(out.as_bstr(), "completed roots released in input order", @r"
                 1 b first
                 2 b second
        ");
        assert_eq!(next_output, 2, "output stopped at root {next_output}");
        assert_eq!(
            progress.writer.as_deref(),
            Some(CLEAR_CURRENT_LINE.as_bytes()),
            "unexpected progress cleanup"
        );
        assert!(!progress.visible, "progress remained visible after cleanup");
    }

    #[test]
    fn fast_roots_do_not_emit_terminal_erases() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("a"), dir.path().join("b")];
        for path in &paths {
            std::fs::write(path, []).unwrap();
        }
        let mut out = Vec::new();
        let mut err = Vec::new();

        aggregate(
            (&mut out, false),
            Some(&mut err),
            WalkOptions {
                threads: 2,
                count_hard_links: true,
                apparent_size: false,
                cross_filesystems: true,
                ignore_dirs: std::collections::BTreeSet::default(),
                ignore_patterns: None,
                metadata_options: crate::TraversalOptions::default(),
                base_dir: None,
            },
            true,
            true,
            ByteFormat::Metric,
            paths.into(),
        )
        .unwrap();

        assert!(
            err.is_empty(),
            "fast roots should not clear unseen progress"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_roots_are_measured_when_staying_on_filesystem() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dangling = dir.path().join("dangling");
        symlink("missing", &dangling).unwrap();
        // `/dev` is typically its own filesystem.
        let cross_device = dir.path().join("cross-device");
        symlink("/dev/null", &cross_device).unwrap();

        for cross_filesystems in [true, false] {
            let mut out = Vec::new();
            let (result, _) = aggregate(
                (&mut out, false),
                None::<Vec<u8>>,
                WalkOptions {
                    threads: 1,
                    count_hard_links: true,
                    apparent_size: true,
                    cross_filesystems,
                    ignore_dirs: std::collections::BTreeSet::default(),
                    ignore_patterns: None,
                    metadata_options: crate::TraversalOptions::default(),
                    base_dir: None,
                },
                false,
                false,
                ByteFormat::Bytes,
                vec![dangling.clone(), cross_device.clone()],
            )
            .unwrap();

            assert_eq!(
                result.num_errors, 0,
                "symlinks are readable even if their target is not (cross_filesystems = {cross_filesystems})"
            );
            assert_eq!(
                byte_counts(&out),
                ["missing".len() as u128, "/dev/null".len() as u128],
                "symlinks count with their own size (cross_filesystems = {cross_filesystems})"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn root_device_error_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("missing");

        let (result, _) = aggregate(
            (Vec::new(), false),
            None::<Vec<u8>>,
            WalkOptions {
                threads: 1,
                count_hard_links: true,
                apparent_size: true,
                cross_filesystems: false,
                ignore_dirs: std::collections::BTreeSet::default(),
                ignore_patterns: None,
                metadata_options: crate::TraversalOptions::default(),
                base_dir: None,
            },
            false,
            true,
            ByteFormat::Bytes,
            vec![root],
        )
        .unwrap();

        assert_eq!(result.num_errors, 1);
    }

    #[test]
    fn ignored_patterns_are_left_out_of_the_reported_size() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("cache")).unwrap();
        std::fs::write(dir.path().join("kept"), [0; 64]).unwrap();
        std::fs::write(dir.path().join("cache/blob"), [0; 4096]).unwrap();

        // Kept outside the traversed tree so they are not counted themselves.
        let patterns_dir = tempfile::tempdir().unwrap();
        let ignore_cache = patterns_dir.path().join("cache-only");
        let ignore_both = patterns_dir.path().join("cache-and-kept");
        std::fs::write(&ignore_cache, "cache/\n").unwrap();
        std::fs::write(&ignore_both, "cache/\nkept\n").unwrap();

        let aggregate_with = |ignore_from: &[PathBuf]| -> (u128, u64) {
            let mut out = Vec::new();
            let (_, statistics) = aggregate(
                (&mut out, false),
                None::<&mut Vec<u8>>,
                WalkOptions {
                    threads: 2,
                    count_hard_links: true,
                    apparent_size: true,
                    cross_filesystems: true,
                    ignore_dirs: std::collections::BTreeSet::default(),
                    ignore_patterns: crate::IgnorePatterns::from_files(ignore_from).unwrap(),
                    metadata_options: crate::TraversalOptions::default(),
                    base_dir: None,
                },
                false,
                true,
                ByteFormat::Bytes,
                vec![dir.path().to_owned()],
            )
            .unwrap();
            let size = byte_counts(&out)
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("expected a byte count in {out:?}"));
            (size, statistics.entries_traversed)
        };

        // Directory entries have a size of their own that differs per filesystem - 4096 bytes on
        // ext4, next to nothing on APFS - so only differences between runs are compared here.
        let (full, full_entries) = aggregate_with(&[]);
        let (without_cache, without_cache_entries) = aggregate_with(&[ignore_cache]);
        let (without_either, without_either_entries) = aggregate_with(&[ignore_both]);
        assert_eq!(full_entries, 4);
        assert_eq!(without_cache_entries, 2);
        assert_eq!(without_either_entries, 1);

        assert!(
            full >= 4096 + 64,
            "without patterns both files are counted, got {full}"
        );
        assert!(
            full - without_cache >= 4096,
            "excluding `cache/` drops at least the 4096-byte file inside it, \
             but only {} bytes disappeared",
            full - without_cache
        );
        assert_eq!(
            without_cache - without_either,
            64,
            "the 64-byte file is still counted until a pattern matches it too"
        );
    }
    #[cfg(windows)]
    #[test]
    fn windows_disk_size_survives_removing_the_entry_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"content").unwrap();
        let entry =
            crate::walk::Entry::from_path(&path, crate::TraversalOptions::default()).unwrap();
        let metadata = entry.metadata.as_ref().unwrap().as_ref().unwrap();
        let expected = metadata.allocated_size();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            size_on_disk(&entry, metadata).unwrap(),
            expected,
            "Windows aggregation should use the already-enumerated allocation size"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_disk_size_preserves_zero_sized_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"content").unwrap();
        let entry =
            crate::walk::Entry::from_path(dir.path(), crate::TraversalOptions::default()).unwrap();
        let metadata = entry.metadata.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(size_on_disk(&entry, metadata).unwrap(), 0);
    }
}
