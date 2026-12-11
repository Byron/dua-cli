//! macOS directory enumeration and metadata collection using `getattrlistbulk`.

use std::{
    ffi::{CString, OsString},
    fmt, fs, io,
    num::NonZeroU64,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

#[cfg(dua_macos_bulk)]
use std::os::{
    fd::{AsRawFd, OwnedFd},
    unix::fs::OpenOptionsExt,
};

mod attributes;

use attributes::{
    AlignedBuffer, DataFork, ParsedRecord, RecordHeader, RootCloneResponse, SF_FIRMLINK,
    STAT_BLOCK_BYTES, VDIR, VLNK, VNON, VREG, invalid_data, parse_record, read_record_length,
    root_clone_attributes,
};

#[cfg(dua_macos_bulk)]
use attributes::requested_attributes;

// A zero-sized buffer avoids heap allocation when every read uses the fallback.
const DIRECTORY_BUFFER_BYTES: usize = if cfg!(dua_macos_bulk) { 64 * 1024 } else { 0 };

/// A macOS filesystem entry produced from native directory metadata.
pub struct Entry {
    /// Distance from the walk root: `0` for the root, `1` and higher for its children.
    pub depth: usize,
    /// File name relative to `parent_path`.
    pub file_name: OsString,
    /// Filesystem entry type without following symbolic links.
    pub file_type: FileType,
    /// Requested metadata or its read error; `None` when [`crate::Options::skip_metadata`] is set.
    pub metadata: Option<io::Result<Metadata>>,
    /// Path containing this entry.
    pub parent_path: Arc<Path>,
    /// Dense identifier of this directory within the current walk, or `None` for non-directories.
    pub directory_id: Option<crate::DirectoryId>,
    /// Dense identifier of the directory containing this entry, or `None` for a walk root.
    pub parent_directory_id: Option<crate::DirectoryId>,
}

impl Entry {
    /// Create an entry for an explicitly requested root without following symbolic links.
    pub fn from_path(path: &Path, options: crate::Options) -> Result<Self, crate::Error> {
        let metadata =
            fs::symlink_metadata(path).map_err(|err| crate::Error::at_path(err, path))?;
        let file_type = FileType::from_std(metadata.file_type());
        let metadata = (!options.skip_metadata).then(|| {
            let data_fork =
                if options.apfs_clone_metadata && metadata.is_file() && metadata.blocks() != 0 {
                    clone_attributes_at(path, &metadata)
                } else {
                    None
                };
            Ok(Metadata::from_std(&metadata, data_fork))
        });
        let (file_name, parent_path) = crate::split_entry_path(path);
        Ok(Self {
            depth: 0,
            file_name,
            file_type,
            metadata,
            parent_path,
            directory_id: None,
            parent_directory_id: None,
        })
    }

    pub(crate) fn read_metadata(mut self, options: crate::Options) -> Self {
        let path = self.path();
        self.metadata = Some(fs::symlink_metadata(&path).map(|metadata| {
            self.file_type = FileType::from_std(metadata.file_type());
            let data_fork =
                if options.apfs_clone_metadata && metadata.is_file() && metadata.blocks() != 0 {
                    clone_attributes_at(&path, &metadata)
                } else {
                    None
                };
            // Both stat and Apple FTS round the filesystem's total allocation to 512-byte blocks.
            Metadata::from_std(&metadata, data_fork)
        }));
        self
    }

    /// Return the full path to this entry.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.parent_path.join(&self.file_name)
    }
}

/// macOS filesystem entry type obtained without following symbolic links.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct FileType {
    kind: u32,
}

impl FileType {
    pub(crate) fn from_std(file_type: fs::FileType) -> Self {
        let kind = if file_type.is_dir() {
            VDIR
        } else if file_type.is_file() {
            VREG
        } else if file_type.is_symlink() {
            VLNK
        } else {
            VNON
        };
        Self { kind }
    }

    /// Return whether this entry is a directory that may be traversed.
    #[must_use]
    pub fn is_dir(self) -> bool {
        self.kind == VDIR
    }

    /// Return whether this entry is a regular file.
    #[must_use]
    pub fn is_file(self) -> bool {
        self.kind == VREG
    }

    /// Return whether this entry is a symbolic link.
    #[must_use]
    pub fn is_symlink(self) -> bool {
        self.kind == VLNK
    }
}

impl fmt::Debug for FileType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            VREG => "File",
            VDIR => "Directory",
            VLNK => "Symlink",
            _ => "Other",
        };
        f.debug_tuple("FileType")
            .field(&format_args!("{kind}"))
            .finish()
    }
}

/// macOS metadata obtained during native directory enumeration.
#[derive(Clone, Copy)]
pub struct Metadata {
    /// Logical file or directory length.
    len: u64,
    /// Total allocation, including resource forks and other extended metadata.
    allocated_size: u64,
    /// Data-fork allocation, or total allocation when extended metadata is unavailable.
    data_allocated_size: u64,
    /// Unlike `ino`, clone identity can be shared by copy-on-write clones with distinct inodes.
    clone_id: Option<NonZeroU64>,
    modified: Option<SystemTime>,
    /// Birth, status-change and access time as Unix seconds (0 = unknown), and the other `stat` fields.
    birth_secs: i64,
    change_secs: i64,
    access_secs: i64,
    uid: u32,
    gid: u32,
    mode: u32,
    flags: u32,
    dev: u64,
    ino: u64,
    nlink: u64,
    file_type: FileType,
}

impl Metadata {
    fn from_std(metadata: &fs::Metadata, data_fork: Option<DataFork>) -> Self {
        let allocated_size = metadata.blocks().saturating_mul(STAT_BLOCK_BYTES);
        let file_type = FileType::from_std(metadata.file_type());
        let data_fork =
            data_fork.filter(|fork| file_type.is_file() && fork.allocated_size <= allocated_size);
        Self {
            len: metadata.len(),
            allocated_size,
            data_allocated_size: data_fork.map_or(allocated_size, |fork| fork.allocated_size),
            clone_id: data_fork.and_then(|fork| fork.clone_id),
            modified: metadata.modified().ok(),
            birth_secs: std::os::macos::fs::MetadataExt::st_birthtime(metadata),
            change_secs: metadata.ctime(),
            access_secs: metadata.atime(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
            flags: std::os::macos::fs::MetadataExt::st_flags(metadata),
            dev: metadata.dev(),
            ino: metadata.ino(),
            nlink: metadata.nlink(),
            file_type,
        }
    }

    /// Return the logical file or directory length.
    #[must_use]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Return the number of bytes physically allocated to the file or directory.
    #[must_use]
    pub fn allocated_size(&self) -> u64 {
        self.allocated_size
    }

    /// Return data-fork allocation, or total allocation when separate fork metadata is unavailable.
    #[must_use]
    pub fn data_allocated_size(&self) -> u64 {
        self.data_allocated_size
    }

    /// Return the allocated size as 512-byte filesystem accounting blocks.
    #[must_use]
    pub fn blocks(&self) -> u64 {
        self.allocated_size.div_ceil(STAT_BLOCK_BYTES)
    }

    /// Return the last modification time.
    pub fn modified(&self) -> io::Result<SystemTime> {
        self.modified
            .ok_or_else(|| invalid_data("macOS modification time is unavailable"))
    }

    /// Return the creation (birth) time in Unix seconds, or 0 if unknown.
    #[must_use]
    pub fn birthtime(&self) -> i64 {
        self.birth_secs
    }

    /// Return the status-change time in Unix seconds, or 0 if unknown.
    #[must_use]
    pub fn ctime(&self) -> i64 {
        self.change_secs
    }

    /// Return the last access time in Unix seconds, or 0 if unknown.
    #[must_use]
    pub fn atime(&self) -> i64 {
        self.access_secs
    }

    /// Return the owner's user id.
    #[must_use]
    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Return the owner's group id.
    #[must_use]
    pub fn gid(&self) -> u32 {
        self.gid
    }

    /// Return the file type and permission bits, as `st_mode`.
    #[must_use]
    pub fn mode(&self) -> u32 {
        self.mode
    }

    /// Return the BSD file flags, as `st_flags`.
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.flags
    }

    /// Return the device number of the filesystem containing this entry.
    #[must_use]
    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// Return the filesystem inode number.
    #[must_use]
    pub fn ino(&self) -> u64 {
        self.ino
    }

    /// Return the number of hard links to this entry.
    ///
    /// Directories use path metadata because the Apple FTS contract does not synthesize their
    /// `stat` fields from bulk attributes.
    #[must_use]
    pub fn nlink(&self) -> u64 {
        self.nlink
    }

    /// Return whether this metadata describes a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.file_type.is_file()
    }

    /// Return the shared APFS content identifier for a file that may have full clones.
    ///
    /// Clone identifiers are meaningful only within the same filesystem device.
    #[must_use]
    pub fn clone_id(&self) -> Option<NonZeroU64> {
        self.clone_id
    }
}

pub(crate) struct ReadDir {
    #[cfg(dua_macos_bulk)]
    directory: OwnedFd,
    fallback: Option<fs::ReadDir>,
    buffer: Box<AlignedBuffer<DIRECTORY_BUFFER_BYTES>>,
    offset: usize,
    remaining: usize,
    exhausted: bool,
    /// Consecutive metadata refills spending more time waiting than executing.
    waiting_reads: u8,
    /// Whether bulk reads request APFS extended attributes; disabled when they cannot be served.
    /// Note that this makes the call more expensive.
    extended_attributes: bool,
    listing_error: Option<i32>,
    parent_path: Arc<Path>,
    depth: usize,
}

impl ReadDir {
    fn record_metadata_time(&mut self, elapsed: Duration, cpu: Option<Duration>) {
        self.waiting_reads = if cpu.is_some_and(|cpu| !cpu.is_zero() && cpu < elapsed / 2) {
            self.waiting_reads.saturating_add(1)
        } else {
            0
        };
    }

    /// Buffer at most two initial bulk refills before the caller chooses its metadata strategy.
    /// Call before iteration; unparsed records stay in this reader for streaming.
    pub(crate) fn probe_metadata(&mut self) -> Vec<io::Result<Entry>> {
        self.probe_metadata_with_cpu_time(thread_cpu_time)
    }

    /// Probe at most two initial bulk refills using an injectable cumulative thread CPU clock.
    /// Call before iteration. Returns consumed entries (excluding `.` and `..`) and any encountered
    /// errors; unparsed records remain in the reader for streaming.
    ///
    /// Each refill compares CPU time with wall time: CPU time below half the elapsed time means
    /// waiting exceeded execution. This ratio avoids an absolute latency threshold that would
    /// classify a slow CPU as slow I/O. Two consecutive waiting samples enable parallel metadata;
    /// a non-waiting sample or an unavailable, zero, or backwards CPU measurement stops the probe.
    /// The classification remains sensitive to scheduling, since time off-CPU also counts as waiting.
    fn probe_metadata_with_cpu_time(
        &mut self,
        mut cpu_time: impl FnMut() -> Option<Duration>,
    ) -> Vec<io::Result<Entry>> {
        let mut entries = Vec::new();
        for _ in 0..2 {
            if self.exhausted || self.fallback.is_some() {
                break;
            }
            let cpu_start = cpu_time();
            let start = Instant::now();
            match self.refill() {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    entries.push(Err(error));
                    break;
                }
            }
            // A filesystem fallback or listing without metadata is not a bulk metadata sample.
            if self.remaining == 0 || self.listing_error.is_some() {
                break;
            }
            let elapsed = start.elapsed();
            let cpu = cpu_start.and_then(|start| cpu_time()?.checked_sub(start));
            self.record_metadata_time(elapsed, cpu);
            // A CPU-bound refill rules out switching. Leave its path stats to the streaming iterator
            // so child jobs can start before the whole buffer has been processed.
            if self.waiting_reads == 0 {
                break;
            }
            while self.remaining != 0 && !self.exhausted {
                match self.next_record() {
                    Ok(entry) if entry.file_name == "." || entry.file_name == ".." => {}
                    entry => entries.push(entry),
                }
            }
        }
        entries
    }

    pub(crate) fn metadata_is_io_bound(&self) -> bool {
        // Waiting must exceed execution on two initial refills, independent of clock speed.
        self.waiting_reads >= 2
    }

    pub(crate) fn open(path: Arc<Path>, depth: usize, options: crate::Options) -> io::Result<Self> {
        #[cfg(dua_macos_bulk)]
        let directory: OwnedFd = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(&path)?
            .into();
        Ok(Self {
            #[cfg(dua_macos_bulk)]
            directory,
            #[cfg(dua_macos_bulk)]
            fallback: None,
            #[cfg(not(dua_macos_bulk))]
            fallback: Some(fs::read_dir(&path)?),
            buffer: Box::new(AlignedBuffer::new()),
            offset: 0,
            remaining: 0,
            exhausted: false,
            waiting_reads: 0,
            extended_attributes: options.apfs_clone_metadata,
            listing_error: None,
            parent_path: path,
            depth,
        })
    }

    /// Refill the bulk-record buffer or activate ordinary directory iteration when the filesystem
    /// does not support bulk enumeration.
    ///
    /// Returns `true` when iteration can continue, either because bulk records are available or
    /// because `self.fallback` was initialized. Returns `false` when the directory is exhausted.
    #[cfg(dua_macos_bulk)]
    fn refill(&mut self) -> io::Result<bool> {
        loop {
            let list_only = self.listing_error.is_some();
            let include_apfs = self.extended_attributes && !list_only;
            let mut attributes = requested_attributes(list_only, include_apfs);
            let mut options = if list_only {
                0
            } else {
                u64::from(libc::FSOPT_PACK_INVAL_ATTRS)
            };
            if include_apfs {
                options |= u64::from(libc::FSOPT_ATTR_CMN_EXTENDED);
            }
            // Apple FTS, and therefore macOS `du`, uses packed invalid attributes when collecting
            // full metadata. APFS clone metadata is an optional extension of that same layout.
            // SAFETY: the directory descriptor is owned and remains open, `attributes` is a valid
            // initialized Darwin attrlist, and the aligned buffer is writable for its exact size.
            let count = unsafe {
                libc::getattrlistbulk(
                    self.directory.as_raw_fd(),
                    (&raw mut attributes).cast(),
                    self.buffer.as_mut_bytes().as_mut_ptr().cast(),
                    self.buffer.as_bytes().len(),
                    options,
                )
            };
            if count > 0 {
                self.offset = 0;
                self.remaining = usize::try_from(count)
                    .map_err(|_| invalid_data("macOS directory record count is invalid"))?;
                return Ok(true);
            }
            if count == 0 {
                self.exhausted = true;
                return Ok(false);
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if self.listing_error.is_none() && error.raw_os_error() == Some(libc::EACCES) {
                self.listing_error = Some(libc::EACCES);
                self.extended_attributes = false;
                continue;
            }
            if self.extended_attributes
                && error.raw_os_error().is_some_and(|errno| {
                    [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS].contains(&errno)
                })
            {
                self.extended_attributes = false;
                continue;
            }
            if error.kind() == io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(libc::ENOTSUP)
                || error.raw_os_error() == Some(libc::EOPNOTSUPP)
            {
                match fs::read_dir(&self.parent_path) {
                    Ok(entries) => {
                        self.fallback = Some(entries);
                        return Ok(true);
                    }
                    Err(error) => {
                        self.exhausted = true;
                        return Err(error);
                    }
                }
            }
            self.exhausted = true;
            return Err(error);
        }
    }

    #[cfg(not(dua_macos_bulk))]
    fn refill(&mut self) -> io::Result<bool> {
        self.fallback = Some(fs::read_dir(&self.parent_path)?);
        Ok(true)
    }

    fn fallback_entry(&self, entry: fs::DirEntry) -> Entry {
        let file_name = entry.file_name();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map(|metadata| {
            let data_fork =
                if self.extended_attributes && metadata.is_file() && metadata.blocks() != 0 {
                    clone_attributes_at(&path, &metadata)
                } else {
                    None
                };
            Metadata::from_std(&metadata, data_fork)
        });
        let file_type = metadata.as_ref().map_or_else(
            |_| {
                entry
                    .file_type()
                    .map_or(FileType { kind: VNON }, FileType::from_std)
            },
            |metadata| metadata.file_type,
        );
        Entry {
            depth: self.depth,
            file_name,
            file_type,
            metadata: Some(metadata),
            parent_path: Arc::clone(&self.parent_path),
            directory_id: None,
            parent_directory_id: None,
        }
    }

    fn next_record(&mut self) -> io::Result<Entry> {
        let bytes = self.buffer.as_bytes();
        let buffer_len = bytes.len();
        if self.offset > buffer_len.saturating_sub(size_of::<u32>()) {
            self.exhausted = true;
            return Err(invalid_data("macOS directory record has no length"));
        }
        let length = read_record_length(&bytes[self.offset..])?;
        let Some(end) = self
            .offset
            .checked_add(length)
            .filter(|end| length >= size_of::<RecordHeader>() && *end <= buffer_len)
        else {
            self.exhausted = true;
            return Err(invalid_data("macOS directory record exceeds its buffer"));
        };
        let record = &bytes[self.offset..end];
        self.offset = end;
        self.remaining -= 1;

        let mut parsed = parse_record(
            record,
            self.listing_error.is_none(),
            self.extended_attributes,
        )?;
        let file_name = parsed
            .file_name
            .take()
            .ok_or_else(|| invalid_data("macOS directory record has no filename"))?;
        let metadata_error = if parsed.error != 0 {
            Some(parsed.error.cast_signed())
        } else {
            self.listing_error
        };
        let file_type = FileType {
            kind: parsed.object_type.unwrap_or(VNON),
        };
        let metadata = if let Some(error) = metadata_error {
            Err(io::Error::from_raw_os_error(error))
        } else {
            let metadata_from_path = || {
                fs::symlink_metadata(self.parent_path.join(&file_name))
                    .map(|metadata| Metadata::from_std(&metadata, None))
            };
            // XNU uses NOCROSSMOUNT for bulk lookup. Directories fall through the FTS contract
            // below, while firmlinks need an explicit path lookup to expose the visible target.
            let firmlink = parsed.flags & SF_FIRMLINK != 0;
            if firmlink || !parsed.satisfies_fts_stat_contract() {
                metadata_from_path()
            } else {
                parsed.metadata(file_type).or_else(|_| metadata_from_path())
            }
        };
        let file_type = metadata
            .as_ref()
            .map_or(file_type, |metadata| metadata.file_type);
        Ok(Entry {
            depth: self.depth,
            file_name,
            file_type,
            metadata: Some(metadata),
            parent_path: Arc::clone(&self.parent_path),
            directory_id: None,
            parent_directory_id: None,
        })
    }
}

/// User and kernel CPU time for the calling worker; clock failures leave bulk reads enabled.
///
/// Differences between these readings count only time the worker spends executing on a CPU.
/// Differences between [`std::time::Instant::now()`] readings also include time blocked on I/O
/// or waiting to be scheduled. Comparing the two lets the probe distinguish execution from waiting.
#[cfg(dua_macos_clock_gettime)]
fn thread_cpu_time() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is writable and CLOCK_THREAD_CPUTIME_ID accepts the calling thread.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut time) } != 0 {
        return None;
    }
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}

#[cfg(not(dua_macos_clock_gettime))]
fn thread_cpu_time() -> Option<Duration> {
    None
}

impl Iterator for ReadDir {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(fallback) = &mut self.fallback {
                let entry = fallback.next()?;
                return Some(entry.map(|entry| self.fallback_entry(entry)));
            }
            if self.exhausted {
                return None;
            }
            if self.remaining == 0 {
                match self.refill() {
                    Ok(true) => continue,
                    Ok(false) => return None,
                    Err(error) => return Some(Err(error)),
                }
            }
            match self.next_record() {
                Ok(entry) if entry.file_name == "." || entry.file_name == ".." => {}
                Ok(entry) => return Some(Ok(entry)),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

fn clone_attributes_at(path: &Path, metadata: &fs::Metadata) -> Option<DataFork> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attributes = root_clone_attributes();
    let mut buffer = AlignedBuffer::<{ size_of::<RootCloneResponse>() }>::new();
    // SAFETY: `path` is a valid NUL-terminated C string, `attributes` is initialized, and the
    // aligned output array remains uniquely writable for its full reported byte length.
    let result = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut attributes).cast(),
            buffer.as_mut_bytes().as_mut_ptr().cast(),
            buffer.as_bytes().len(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    if result != 0 {
        return None;
    }
    let bytes = buffer.as_bytes();
    let length = read_record_length(bytes).ok()?;
    let record = bytes.get(..length)?;
    let parsed = parse_record(record, false, true).ok()?;
    if parsed.device != Some(metadata.dev()) || parsed.inode != Some(metadata.ino()) {
        return None;
    }
    parsed.data_fork()
}

impl ParsedRecord {
    fn metadata(&self, file_type: FileType) -> io::Result<Metadata> {
        debug_assert!(
            !file_type.is_dir(),
            "directories must fail the Apple FTS stat contract and use path metadata"
        );
        let len = self
            .file_length
            .ok_or_else(|| invalid_data("missing file length"))?;
        let allocated_size = self
            .file_allocated
            .ok_or_else(|| invalid_data("missing file allocation"))?;
        let nlink = self
            .file_links
            .ok_or_else(|| invalid_data("missing file hard-link count"))?;
        let data_fork = self
            .data_fork()
            .filter(|fork| file_type.is_file() && fork.allocated_size <= allocated_size);

        Ok(Metadata {
            len,
            allocated_size,
            data_allocated_size: data_fork.map_or(allocated_size, |fork| fork.allocated_size),
            clone_id: data_fork.and_then(|fork| fork.clone_id),
            modified: Some(
                self.modified
                    .ok_or_else(|| invalid_data("missing modification timestamp"))?,
            ),
            birth_secs: self.birth_secs,
            change_secs: self.change_secs,
            access_secs: self.access_secs,
            uid: self.uid,
            gid: self.gid,
            mode: self.mode,
            flags: self.flags,
            dev: self
                .device
                .ok_or_else(|| invalid_data("missing device number"))?,
            ino: self
                .inode
                .ok_or_else(|| invalid_data("missing inode number"))?,
            nlink,
            file_type,
        })
    }
}

#[cfg(test)]
mod tests;
