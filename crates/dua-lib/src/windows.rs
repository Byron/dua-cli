//! Windows filesystem enumeration support.

use std::{
    ffi::OsString,
    fmt, fs, io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, FileAttributeTagInfo, FileIdBothDirectoryInfo, FileStandardInfo,
        GetFileInformationByHandle, GetFileInformationByHandleEx, OPEN_EXISTING, SYNCHRONIZE,
    },
};

#[cfg(any(test, feature = "unstable"))]
use windows_sys::Win32::Storage::FileSystem;

const DIRECTORY_BUFFER_WORDS: usize = 8 * 1024;
const NAME_SURROGATE_BIT: u32 = 0x2000_0000;

/// A filesystem entry produced by the Windows directory walker.
pub struct Entry {
    /// Distance from the walk root: `0` for the root, `1` for its children, and so on.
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
    /// Create an entry from a filesystem path.
    pub fn from_path(path: &Path, options: crate::Options) -> Result<Self, crate::Error> {
        Self::from_path_inner(path, options).map_err(|err| crate::Error::at_path(err, path))
    }

    fn from_path_inner(path: &Path, options: crate::Options) -> io::Result<Self> {
        let handle = OwnedHandle::open(
            path,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        let (file_name, parent_path) = match path.file_name() {
            Some(file_name) => (file_name.to_owned(), path.parent().unwrap_or(Path::new(""))),
            None => (path.as_os_str().to_owned(), Path::new("")),
        };
        if options.skip_metadata {
            return Ok(Self {
                depth: 0,
                file_name,
                file_type: handle.file_type()?,
                metadata: None,
                parent_path: Arc::from(parent_path),
                directory_id: None,
                parent_directory_id: None,
            });
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `handle` is owned and valid, and `info` is writable for the call's duration.
        if unsafe { GetFileInformationByHandle(handle.0, &raw mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut standard = FILE_STANDARD_INFO::default();
        // SAFETY: the output pointer and byte count describe the initialized `standard` value.
        if unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileStandardInfo,
                (&raw mut standard).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let file_type = if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            handle.file_type()?
        } else {
            FileType::from_attributes(info.dwFileAttributes, 0)
        };
        let file_id = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
        let metadata = Metadata {
            len: u64::from(info.nFileSizeHigh) << 32 | u64::from(info.nFileSizeLow),
            allocated_size: standard.AllocationSize.max(0).cast_unsigned(),
            modified: filetime_to_system_time(
                u64::from(info.ftLastWriteTime.dwHighDateTime) << 32
                    | u64::from(info.ftLastWriteTime.dwLowDateTime),
            ),
            volume_serial: u64::from(info.dwVolumeSerialNumber),
            file_id: (file_id != 0).then_some(file_id),
            #[cfg(any(test, feature = "unstable"))]
            file_attributes: FileAttributes::from_bits_retain(info.dwFileAttributes),
        };
        Ok(Self {
            depth: 0,
            file_name,
            file_type,
            metadata: Some(Ok(metadata)),
            parent_path: Arc::from(parent_path),
            directory_id: None,
            parent_directory_id: None,
        })
    }

    /// Return the full path to this entry.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.parent_path.join(&self.file_name)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
/// Windows filesystem entry type derived from directory attributes and reparse tags.
pub struct FileType {
    is_dir: bool,
    is_symlink: bool,
}

impl FileType {
    pub(crate) fn from_std(file_type: fs::FileType) -> Self {
        Self {
            is_dir: file_type.is_dir(),
            is_symlink: file_type.is_symlink(),
        }
    }

    fn from_attributes(attributes: u32, reparse_tag: u32) -> Self {
        let is_symlink =
            attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && reparse_tag & NAME_SURROGATE_BIT != 0;
        Self {
            is_dir: !is_symlink && attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
            is_symlink,
        }
    }

    /// Return whether this entry is a directory that may be traversed.
    #[must_use]
    pub fn is_dir(self) -> bool {
        self.is_dir
    }

    /// Return whether this entry is a regular file.
    #[must_use]
    pub fn is_file(self) -> bool {
        !self.is_dir && !self.is_symlink
    }

    /// Return whether this entry is a symbolic link or junction.
    #[must_use]
    pub fn is_symlink(self) -> bool {
        self.is_symlink
    }
}

impl fmt::Debug for FileType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.is_symlink() {
            "Symlink"
        } else if self.is_dir() {
            "Directory"
        } else {
            "File"
        };
        f.debug_tuple("FileType")
            .field(&format_args!("{kind}"))
            .finish()
    }
}

#[cfg(any(test, feature = "unstable"))]
bitflags::bitflags! {
    /// Combinable Windows filesystem attributes returned by [`Metadata::file_attributes`].
    ///
    /// Available with the `unstable` feature.
    ///
    /// Test flags with [`Self::contains`], for example
    /// `attributes.contains(FileAttributes::READONLY | FileAttributes::HIDDEN)`.
    /// Unknown bits are retained for compatibility with future Windows versions.
    ///
    /// See [File Attribute Constants] for platform-specific semantics and availability.
    ///
    /// [File Attribute Constants]: https://learn.microsoft.com/en-us/windows/win32/fileio/file-attribute-constants
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub struct FileAttributes: u32 {
        /// The file is read-only; Windows does not honor this flag on directories.
        const READONLY = FileSystem::FILE_ATTRIBUTE_READONLY;
        /// The file or directory is hidden.
        const HIDDEN = FileSystem::FILE_ATTRIBUTE_HIDDEN;
        /// The file or directory is used by the operating system.
        const SYSTEM = FileSystem::FILE_ATTRIBUTE_SYSTEM;
        /// The entry is a directory, possibly a directory reparse point.
        const DIRECTORY = FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        /// The file or directory is marked for archiving.
        const ARCHIVE = FileSystem::FILE_ATTRIBUTE_ARCHIVE;
        /// Reserved for system use.
        const DEVICE = FileSystem::FILE_ATTRIBUTE_DEVICE;
        /// No other attributes are set; this flag is only valid alone.
        const NORMAL = FileSystem::FILE_ATTRIBUTE_NORMAL;
        /// The file is used for temporary storage.
        const TEMPORARY = FileSystem::FILE_ATTRIBUTE_TEMPORARY;
        /// The file is sparse.
        const SPARSE_FILE = FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;
        /// The entry has a reparse point; this does not necessarily mean it is a symlink.
        const REPARSE_POINT = FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        /// The file is compressed, or new children inherit compression from this directory.
        const COMPRESSED = FileSystem::FILE_ATTRIBUTE_COMPRESSED;
        /// The file's data is not immediately available locally.
        const OFFLINE = FileSystem::FILE_ATTRIBUTE_OFFLINE;
        /// The file or directory is excluded from content indexing.
        const NOT_CONTENT_INDEXED = FileSystem::FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;
        /// The file is encrypted, or new children inherit encryption from this directory.
        const ENCRYPTED = FileSystem::FILE_ATTRIBUTE_ENCRYPTED;
        /// Integrity checking is enabled on a supported filesystem.
        const INTEGRITY_STREAM = FileSystem::FILE_ATTRIBUTE_INTEGRITY_STREAM;
        /// Reserved for system use.
        const VIRTUAL = FileSystem::FILE_ATTRIBUTE_VIRTUAL;
        /// The data is excluded from background integrity scanning.
        const NO_SCRUB_DATA = FileSystem::FILE_ATTRIBUTE_NO_SCRUB_DATA;
        /// Enumeration reports a virtual entry whose opening may fetch remote data.
        /// This bit aliases the internal `FILE_ATTRIBUTE_EA` flag in other contexts.
        const RECALL_ON_OPEN = FileSystem::FILE_ATTRIBUTE_RECALL_ON_OPEN;
        /// The user intends to keep the file or directory fully available locally.
        const PINNED = FileSystem::FILE_ATTRIBUTE_PINNED;
        /// The user intends not to retain the file or directory locally when inactive.
        const UNPINNED = FileSystem::FILE_ATTRIBUTE_UNPINNED;
        /// Accessing file data or enumerating the directory may fetch remote content.
        const RECALL_ON_DATA_ACCESS = FileSystem::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

        // Windows may introduce additional flags; retain them in bitwise operations too.
        const _ = !0;
    }
}

#[derive(Clone, Copy)]
/// Metadata supplied by Windows directory enumeration.
pub struct Metadata {
    len: u64,
    allocated_size: u64,
    modified: SystemTime,
    volume_serial: u64,
    file_id: Option<u64>,
    #[cfg(any(test, feature = "unstable"))]
    file_attributes: FileAttributes,
}

impl Metadata {
    /// Return the logical file size.
    #[must_use]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Return the number of allocated bytes.
    #[must_use]
    pub fn allocated_size(&self) -> u64 {
        self.allocated_size
    }

    #[allow(clippy::unnecessary_wraps)]
    /// Return the last modification time.
    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }

    /// Return the volume and file identifiers used to recognize hard links.
    #[must_use]
    pub fn hard_link_id(&self) -> Option<(u64, u64)> {
        self.file_id.map(|file_id| (self.volume_serial, file_id))
    }

    /// Return the file or directory's attributes as a typed flag set.
    ///
    /// Available with the `unstable` feature.
    ///
    /// Use [`FileAttributes::contains`] to test individual flags or combinations.
    /// Attributes come from `BY_HANDLE_FILE_INFORMATION.dwFileAttributes` for explicit
    /// paths and [`FILE_ID_BOTH_DIR_INFO.FileAttributes`] for directory entries.
    /// Availability and meaning of individual flags depend on the filesystem and query;
    /// the native bits, including unknown flags, are preserved without additional queries.
    ///
    /// [`FILE_ID_BOTH_DIR_INFO.FileAttributes`]: https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_id_both_dir_info
    #[cfg(any(test, feature = "unstable"))]
    #[must_use]
    pub fn file_attributes(&self) -> FileAttributes {
        self.file_attributes
    }
}

pub(crate) fn read_dir_types(path: &Path) -> io::Result<fs::ReadDir> {
    let verbatim = absolute_verbatim_path(path)?;
    fs::read_dir(PathBuf::from(OsString::from_wide(
        &verbatim[..verbatim.len() - 1],
    )))
}

pub(crate) struct ReadDir {
    handle: OwnedHandle,
    buffer: Vec<u64>,
    next_offset: Option<usize>,
    exhausted: bool,
    parent_path: Arc<Path>,
    depth: usize,
    volume_serial: u64,
}

impl ReadDir {
    pub(crate) fn open(
        path: Arc<Path>,
        depth: usize,
        _options: crate::Options,
    ) -> io::Result<Self> {
        let handle = OwnedHandle::open(&path, FILE_LIST_DIRECTORY | SYNCHRONIZE, 0)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `handle` is owned and valid, and `info` is writable for the call's duration.
        if unsafe { GetFileInformationByHandle(handle.0, &raw mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            buffer: vec![0; DIRECTORY_BUFFER_WORDS],
            next_offset: None,
            exhausted: false,
            parent_path: path,
            depth,
            volume_serial: u64::from(info.dwVolumeSerialNumber),
        })
    }

    fn refill(&mut self) -> io::Result<bool> {
        // SAFETY: the aligned buffer is writable for its full reported byte length, and the owned
        // directory handle remains valid while `self` lives.
        let result = unsafe {
            GetFileInformationByHandleEx(
                self.handle.0,
                FileIdBothDirectoryInfo,
                self.buffer.as_mut_ptr().cast(),
                (self.buffer.len() * size_of::<u64>()) as u32,
            )
        };
        if result != 0 {
            self.next_offset = Some(0);
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if matches!(
            error.raw_os_error().map(i32::cast_unsigned),
            Some(ERROR_NO_MORE_FILES | ERROR_HANDLE_EOF)
        ) {
            self.exhausted = true;
            Ok(false)
        } else {
            self.exhausted = true;
            Err(error)
        }
    }

    fn entry_at(&self, offset: usize) -> io::Result<(Entry, Option<usize>)> {
        const HEADER_SIZE: usize = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let buffer_len = self.buffer.len() * size_of::<u64>();
        if offset
            .checked_add(HEADER_SIZE)
            .is_none_or(|end| end > buffer_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows directory record header exceeds its buffer",
            ));
        }
        let mut info = FILE_ID_BOTH_DIR_INFO::default();
        // SAFETY: `offset + HEADER_SIZE <= buffer_len` was validated above, and `HEADER_SIZE`
        // is the byte offset of `FileName` within `FILE_ID_BOTH_DIR_INFO`. Copying `HEADER_SIZE`
        // bytes as `u8` requires no alignment and stays in-bounds of both `self.buffer` and `info`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.buffer.as_ptr().cast::<u8>().add(offset),
                (&raw mut info).cast::<u8>(),
                HEADER_SIZE,
            );
        }
        if info.FileNameLength % 2 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows directory record has an odd UTF-16 byte length",
            ));
        }
        let name_len = (info.FileNameLength / 2) as usize;
        let name_bytes = name_len.checked_mul(size_of::<u16>()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Windows filename is too large")
        })?;
        if offset
            .checked_add(HEADER_SIZE)
            .and_then(|start| start.checked_add(name_bytes))
            .is_none_or(|end| end > buffer_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows directory filename exceeds its buffer",
            ));
        }
        // SAFETY: the filename range was validated against the buffer above. It may be unaligned,
        // so each UTF-16 code unit is copied with `read_unaligned` below.
        let name_ptr = unsafe {
            self.buffer
                .as_ptr()
                .byte_add(offset + HEADER_SIZE)
                .cast::<u16>()
        };
        let name = (0..name_len)
            // SAFETY: `idx` stays within the validated filename range.
            .map(|idx| unsafe { name_ptr.add(idx).read_unaligned() })
            .collect::<Vec<_>>();
        let file_name = OsString::from_wide(&name);
        let next_offset = if info.NextEntryOffset == 0 {
            None
        } else {
            let next = offset
                .checked_add(info.NextEntryOffset as usize)
                .filter(|next| {
                    next.checked_add(HEADER_SIZE)
                        .is_some_and(|end| end <= buffer_len)
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Windows directory record offset exceeds its buffer",
                    )
                })?;
            Some(next)
        };
        let file_type = FileType::from_attributes(info.FileAttributes, info.EaSize);
        let file_id = info.FileId.cast_unsigned();
        let file_id = (file_id != 0).then_some(file_id);
        Ok((
            Entry {
                depth: self.depth,
                file_name,
                file_type,
                metadata: Some(Ok(Metadata {
                    len: info.EndOfFile.max(0).cast_unsigned(),
                    allocated_size: info.AllocationSize.max(0).cast_unsigned(),
                    modified: filetime_to_system_time(info.LastWriteTime.max(0).cast_unsigned()),
                    volume_serial: self.volume_serial,
                    file_id,
                    #[cfg(any(test, feature = "unstable"))]
                    file_attributes: FileAttributes::from_bits_retain(info.FileAttributes),
                })),
                parent_path: Arc::clone(&self.parent_path),
                directory_id: None,
                parent_directory_id: None,
            },
            next_offset,
        ))
    }
}

impl Iterator for ReadDir {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.exhausted {
                return None;
            }
            if self.next_offset.is_none() {
                match self.refill() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(err) => return Some(Err(err)),
                }
            }
            let offset = self.next_offset.take().expect("refill provides an offset");
            match self.entry_at(offset) {
                Ok((entry, next_offset)) => {
                    self.next_offset = next_offset;
                    if entry.file_name == "." || entry.file_name == ".." {
                        continue;
                    }
                    return Some(Ok(entry));
                }
                Err(err) => {
                    self.exhausted = true;
                    return Some(Err(err));
                }
            }
        }
    }
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn file_type(&self) -> io::Result<FileType> {
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: the owned handle is valid, and the output pointer and length describe `tag`.
        if unsafe {
            GetFileInformationByHandleEx(
                self.0,
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(FileType::from_attributes(
            tag.FileAttributes,
            tag.ReparseTag,
        ))
    }

    fn open(path: &Path, access: u32, extra_flags: u32) -> io::Result<Self> {
        let path = absolute_verbatim_path(path)?;
        // SAFETY: `path` is null-terminated and all remaining pointer arguments follow the
        // `CreateFileW` contract. A successful handle is exclusively owned by the return value.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | extra_flags,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
}

const SEP: u16 = b'\\' as u16;
const ALT_SEP: u16 = b'/' as u16;
const VERBATIM_PREFIX: &[u16] = &[SEP, SEP, b'?' as u16, SEP];
const NT_PREFIX: &[u16] = &[SEP, b'?' as u16, b'?' as u16, SEP];
const DEVICE_PREFIX: &[u16] = &[SEP, SEP, b'.' as u16, SEP];

fn is_verbatim_or_nt_prefixed(encoded: &[u16]) -> bool {
    encoded.starts_with(VERBATIM_PREFIX) || encoded.starts_with(NT_PREFIX)
}

fn absolute_verbatim_path(path: &Path) -> io::Result<Vec<u16>> {
    let encoded = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let mut verbatim = if is_verbatim_or_nt_prefixed(&encoded) {
        encoded
    } else {
        let absolute = absolute_without_name_normalization(path)?;
        verbatim_path_units(&absolute)
    };
    verbatim.push(0);
    Ok(verbatim)
}

/// Turn the absolute `path` into its verbatim form as a sequence of UTF-16 units,
/// without a trailing NUL.
///
/// `\\.\` device paths are rewritten to `\\?\`, UNC paths to `\\?\UNC\`, and ordinary
/// local paths gain a `\\?\` prefix. Paths that already carry a `\\?\` or `\??\` prefix
/// are passed through untouched — `absolute_without_name_normalization()` produces them
/// when a relative path is resolved against a verbatim current directory, and treating
/// them as generic `\\` paths would corrupt them into `\\?\UNC\?\…`.
fn verbatim_path_units(absolute: &Path) -> Vec<u16> {
    let mut encoded = absolute.as_os_str().encode_wide().collect::<Vec<_>>();
    if is_verbatim_or_nt_prefixed(&encoded) {
        return encoded;
    }
    for unit in &mut encoded {
        if *unit == ALT_SEP {
            *unit = SEP;
        }
    }
    if encoded.starts_with(DEVICE_PREFIX) {
        r"\\?\"
            .encode_utf16()
            .chain(encoded.into_iter().skip(4))
            .collect()
    } else if encoded.starts_with(&[SEP, SEP]) {
        r"\\?\UNC\"
            .encode_utf16()
            .chain(encoded.into_iter().skip(2))
            .collect()
    } else {
        r"\\?\".encode_utf16().chain(encoded).collect()
    }
}

fn absolute_without_name_normalization(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        let joined = std::env::current_dir()?.join(path);
        if joined.is_absolute() {
            joined
        } else {
            return std::path::absolute(path);
        }
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle` is created only from a successful `CreateFileW` call and closes
        // that handle exactly once here.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn filetime_to_system_time(ticks: u64) -> SystemTime {
    const WINDOWS_TO_UNIX_TICKS: u64 = 116_444_736_000_000_000;
    if ticks >= WINDOWS_TO_UNIX_TICKS {
        UNIX_EPOCH + duration_from_ticks(ticks - WINDOWS_TO_UNIX_TICKS)
    } else {
        UNIX_EPOCH - duration_from_ticks(WINDOWS_TO_UNIX_TICKS - ticks)
    }
}

fn duration_from_ticks(ticks: u64) -> Duration {
    Duration::new(ticks / 10_000_000, ((ticks % 10_000_000) * 100) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::MetadataExt;

    #[test]
    fn type_flags_match_windows_symlink_metadata_semantics() {
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
        const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
        const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;

        let file = FileType::from_attributes(FILE_ATTRIBUTE_NORMAL, 0);
        assert!(!file.is_dir());
        assert!(file.is_file());
        assert!(!file.is_symlink());
        assert_eq!(format!("{file:?}"), "FileType(File)");
        let dir = FileType::from_attributes(FILE_ATTRIBUTE_DIRECTORY, 0);
        assert!(dir.is_dir());
        assert!(!dir.is_file());
        assert!(!dir.is_symlink());
        assert_eq!(format!("{dir:?}"), "FileType(Directory)");
        for tag in [IO_REPARSE_TAG_SYMLINK, IO_REPARSE_TAG_MOUNT_POINT] {
            let link = FileType::from_attributes(
                FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
                tag,
            );
            assert!(!link.is_dir());
            assert!(!link.is_file());
            assert!(link.is_symlink());
            assert_eq!(format!("{link:?}"), "FileType(Symlink)");
        }
        let cloud = FileType::from_attributes(
            FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
            IO_REPARSE_TAG_CLOUD,
        );
        assert!(cloud.is_dir());
        assert!(!cloud.is_symlink());
    }

    #[test]
    fn file_attributes_support_typed_combinations() {
        let attributes: crate::FileAttributes = FileAttributes::from_bits_retain(
            FileSystem::FILE_ATTRIBUTE_READONLY | FileSystem::FILE_ATTRIBUTE_HIDDEN,
        );
        assert!(attributes.contains(FileAttributes::READONLY));
        assert!(attributes.contains(FileAttributes::HIDDEN));
        assert!(attributes.contains(FileAttributes::READONLY | FileAttributes::HIDDEN));
        assert!(!attributes.contains(FileAttributes::DIRECTORY));
        assert!(!attributes.contains(FileAttributes::READONLY | FileAttributes::DIRECTORY));
        assert_eq!(
            format!("{attributes:?}"),
            "FileAttributes(READONLY | HIDDEN)"
        );
        assert!(FileAttributes::from_bits_retain(0).is_empty());
        assert_eq!(
            FileAttributes::from_bits_retain(FileSystem::FILE_ATTRIBUTE_NORMAL),
            FileAttributes::NORMAL
        );
    }

    #[test]
    fn file_attributes_match_std_for_paths_and_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"content").unwrap();
        let original_permissions = fs::symlink_metadata(&path).unwrap().permissions();

        for readonly in [false, true] {
            let mut permissions = original_permissions.clone();
            permissions.set_readonly(readonly);
            fs::set_permissions(&path, permissions).unwrap();

            let expected = fs::symlink_metadata(&path);
            let direct = Entry::from_path(&path, crate::Options::default());
            let entries = crate::ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default())
                .and_then(|entries| entries.collect::<Result<Vec<_>, _>>());

            // Restore permissions before unwrapping results so failures cannot leave a read-only file.
            fs::set_permissions(&path, original_permissions.clone()).unwrap();

            let expected = expected.unwrap().file_attributes();
            let mut entries = entries.unwrap();
            assert_eq!(entries.len(), 1);
            for entry in [direct.unwrap(), entries.pop().unwrap()] {
                let attributes = entry.metadata.unwrap().unwrap().file_attributes();
                assert_eq!(attributes.contains(FileAttributes::READONLY), readonly);
                assert!(!attributes.contains(FileAttributes::DIRECTORY));
                assert_eq!(attributes.bits(), expected);
            }
        }
    }

    #[test]
    fn raw_directory_entries_include_sizes_and_file_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"content").unwrap();
        let mut entries =
            crate::ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default()).unwrap();
        let entry = entries.find_map(Result::ok).unwrap();
        let metadata = entry.metadata.unwrap().unwrap();
        let direct = Entry::from_path(&path, crate::Options::default())
            .unwrap()
            .metadata
            .unwrap()
            .unwrap();
        assert_eq!(metadata.len(), 7);
        assert!(metadata.allocated_size() >= metadata.len());
        assert!(metadata.hard_link_id().is_some());
        assert_eq!(metadata.len(), direct.len());
        assert_eq!(metadata.allocated_size(), direct.allocated_size());
        assert_eq!(metadata.hard_link_id(), direct.hard_link_id());
    }

    #[test]
    fn raw_directory_metadata_matches_handle_metadata_for_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file"), b"content").unwrap();

        let entry = crate::ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default())
            .unwrap()
            .find_map(Result::ok)
            .unwrap();
        let metadata = entry.metadata.unwrap().unwrap();
        let direct = Entry::from_path(&path, crate::Options::default())
            .unwrap()
            .metadata
            .unwrap()
            .unwrap();
        assert_eq!(metadata.len(), direct.len());
        assert_eq!(metadata.allocated_size(), direct.allocated_size());
        assert_eq!(metadata.hard_link_id(), direct.hard_link_id());
        for metadata in [metadata, direct] {
            assert!(
                metadata
                    .file_attributes()
                    .contains(FileAttributes::DIRECTORY)
            );
            assert!(
                !metadata
                    .file_attributes()
                    .contains(FileAttributes::REPARSE_POINT)
            );
        }
    }

    #[test]
    fn root_directory_symlinks_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target).unwrap();
        match std::os::windows::fs::symlink_dir(&target, &link) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return,
            Err(err) => panic!("directory symlink can be created: {err}"),
        }

        for skip_metadata in [false, true] {
            let options = crate::Options {
                skip_metadata,
                ..crate::Options::default()
            };
            let entry = Entry::from_path(&link, options).unwrap();
            assert!(entry.file_type.is_symlink());
            assert!(!entry.file_type.is_dir());

            let entry = crate::ReadDir::open(Arc::from(dir.path()), 1, options)
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| entry.file_name == "link")
                .unwrap();
            assert!(entry.file_type.is_symlink());
            assert!(!entry.file_type.is_dir());
            assert_eq!(entry.metadata.is_none(), skip_metadata);
        }
    }

    #[test]
    fn raw_directory_entries_identify_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        std::fs::write(&original, b"content").unwrap();
        std::fs::hard_link(&original, dir.path().join("link")).unwrap();

        let ids = crate::ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default())
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .metadata
                    .unwrap()
                    .unwrap()
                    .hard_link_id()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }

    #[test]
    fn raw_directory_iteration_refills_its_buffer() {
        let dir = tempfile::tempdir().unwrap();
        for idx in 0..400 {
            let name = format!("{idx:04}-{}", "x".repeat(100));
            std::fs::write(dir.path().join(name), []).unwrap();
        }

        let count = crate::ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default())
            .unwrap()
            .map(Result::unwrap)
            .count();
        assert_eq!(count, 400);
    }

    #[test]
    fn raw_directory_opens_paths_longer_than_max_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut path = dir.path().to_owned();
        while path.as_os_str().encode_wide().count() <= 260 {
            path.push("x".repeat(50));
            std::fs::create_dir(&path).unwrap();
        }
        std::fs::write(path.join("file"), b"content").unwrap();

        for skip_metadata in [false, true] {
            let entries = crate::ReadDir::open(
                Arc::from(path.as_path()),
                1,
                crate::Options {
                    skip_metadata,
                    ..crate::Options::default()
                },
            )
            .unwrap()
            .map(|entry| entry.unwrap().file_name)
            .collect::<Vec<_>>();
            assert_eq!(entries, [OsString::from("file")]);
        }
    }

    #[test]
    fn raw_directory_preserves_verbatim_name_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let mut verbatim_root = OsString::from(r"\\?\");
        verbatim_root.push(dir.path());
        let verbatim_child = PathBuf::from(verbatim_root).join("child.");
        std::fs::create_dir(&verbatim_child).unwrap();
        std::fs::write(verbatim_child.join("file"), b"content").unwrap();

        let ordinary_child = dir.path().join("child.");
        assert!(
            absolute_verbatim_path(&ordinary_child)
                .unwrap()
                .ends_with(&"child.\0".encode_utf16().collect::<Vec<_>>())
        );
        for skip_metadata in [false, true] {
            let entries = crate::ReadDir::open(
                Arc::from(ordinary_child.as_path()),
                1,
                crate::Options {
                    skip_metadata,
                    ..crate::Options::default()
                },
            )
            .unwrap()
            .map(|entry| entry.unwrap().file_name)
            .collect::<Vec<_>>();
            assert_eq!(entries, [OsString::from("file")]);
        }
    }

    #[test]
    fn raw_directory_resolves_parent_components_before_using_verbatim_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"content").unwrap();
        let path = dir.path().join("missing").join("..");

        for skip_metadata in [false, true] {
            let entries = crate::ReadDir::open(
                Arc::from(path.as_path()),
                1,
                crate::Options {
                    skip_metadata,
                    ..crate::Options::default()
                },
            )
            .unwrap()
            .map(|entry| entry.unwrap().file_name)
            .collect::<Vec<_>>();
            assert_eq!(entries, [OsString::from("file")]);
        }
    }

    #[test]
    fn verbatim_path_units_pass_verbatim_and_nt_paths_through() {
        // Resolving a relative path against a verbatim or NT-prefixed current directory
        // yields an absolute path that already carries the prefix. Passing it through
        // the generic `\\` branch would re-prefix it as UNC (`\\?\UNC\?\…`), which then
        // fails with `ERROR_BAD_NETPATH`.
        fn units(path: &str) -> OsString {
            OsString::from_wide(&verbatim_path_units(Path::new(path)))
        }
        assert_eq!(units(r"\\?\D:\dir"), OsString::from(r"\\?\D:\dir"));
        assert_eq!(
            units(r"\\?\UNC\server\share"),
            OsString::from(r"\\?\UNC\server\share")
        );
        assert_eq!(units(r"\??\D:\dir"), OsString::from(r"\??\D:\dir"));
        assert_eq!(units(r"D:\dir"), OsString::from(r"\\?\D:\dir"));
        assert_eq!(units(r"D:/dir"), OsString::from(r"\\?\D:\dir"));
        assert_eq!(units(r"\\.\D:\dir"), OsString::from(r"\\?\D:\dir"));
        assert_eq!(
            units(r"\\server\share\dir"),
            OsString::from(r"\\?\UNC\server\share\dir")
        );
    }

    #[test]
    fn entry_at_reads_short_filename_at_end_of_buffer_without_overreading_padding() {
        const HEADER_SIZE: usize = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        let dir = tempfile::tempdir().unwrap();
        let mut read_dir =
            ReadDir::open(Arc::from(dir.path()), 1, crate::Options::default()).unwrap();

        // 14 u64 words = 112 bytes. Place a 106-byte record (104-byte header + 1 UTF-16 code unit)
        // at offset 6 so only 106 bytes remain in the buffer (< size_of::<FILE_ID_BOTH_DIR_INFO>() == 112).
        read_dir.buffer = vec![0; 14];
        let offset = 112 - (HEADER_SIZE + size_of::<u16>());
        let header = FILE_ID_BOTH_DIR_INFO {
            FileNameLength: 2,
            EndOfFile: 42,
            AllocationSize: 64,
            FileId: 7,
            FileAttributes: FileSystem::FILE_ATTRIBUTE_READONLY
                | FileSystem::FILE_ATTRIBUTE_HIDDEN
                | 0x8000_0000,
            ..FILE_ID_BOTH_DIR_INFO::default()
        };
        let name_unit = u16::from(b'a');
        // SAFETY: `offset + HEADER_SIZE + size_of::<u16>() == 112`, matching the 112-byte buffer.
        unsafe {
            let dst = read_dir.buffer.as_mut_ptr().cast::<u8>().add(offset);
            std::ptr::copy_nonoverlapping((&raw const header).cast::<u8>(), dst, HEADER_SIZE);
            std::ptr::copy_nonoverlapping(
                (&raw const name_unit).cast::<u8>(),
                dst.add(HEADER_SIZE),
                size_of::<u16>(),
            );
        }

        let (entry, next_offset) = read_dir.entry_at(offset).unwrap();
        assert_eq!(entry.file_name, OsString::from("a"));
        assert_eq!(next_offset, None);
        let metadata = entry.metadata.unwrap().unwrap();
        assert_eq!(metadata.len(), 42);
        assert_eq!(metadata.allocated_size(), 64);
        let attributes = metadata.file_attributes();
        assert!(attributes.contains(FileAttributes::READONLY | FileAttributes::HIDDEN));
        assert_eq!(attributes.bits(), header.FileAttributes);
        assert_eq!(
            (attributes & FileAttributes::all()).bits(),
            header.FileAttributes
        );

        // A buffer smaller than HEADER_SIZE must fail cleanly rather than saturating to 0.
        read_dir.buffer = vec![0; 1];
        assert_eq!(
            read_dir.entry_at(0).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
