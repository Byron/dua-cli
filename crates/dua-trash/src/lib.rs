//! Move filesystem entries to the system trash. macOS uses Foundation's
//! `NSFileManager` to choose the trash location and handle name collisions.
//! Linux follows the [freedesktop Trash Specification].
//!
//! [freedesktop Trash Specification]: https://specifications.freedesktop.org/trash/latest/
#![forbid(unsafe_code)]
#![deny(missing_docs)]

use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
mod freedesktop;
#[cfg(target_os = "macos")]
mod macos;

/// The locations of an item before and after it was moved to the trash.
///
/// Save both paths to move the item back in a later invocation. Check that the
/// item is still at `trashed_path` and that restoring it won't replace anything
/// at `original_path`.
#[derive(Debug)]
pub struct TrashedItem {
    /// Absolute path to the original entry, including its on-disk name.
    pub original_path: PathBuf,
    /// Absolute path assigned by the platform, which may rename the item.
    pub trashed_path: PathBuf,
}

/// Whether this build has a trash implementation for the current platform.
///
/// Individual operations can still fail depending on the item and filesystem.
#[must_use]
pub const fn is_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

/// Move a file or directory to the system trash and return its locations.
///
/// On Linux the entry is moved by rename on the same mount. If no suitable trash
/// is available there, the operation fails and leaves the original in place.
///
/// The platform determines which other file types it supports. Returns
/// [`io::ErrorKind::Unsupported`] on platforms without an implementation.
pub fn trash(path: impl AsRef<Path>) -> io::Result<TrashedItem> {
    #[cfg(target_os = "linux")]
    {
        freedesktop::trash(path.as_ref())
    }
    #[cfg(target_os = "macos")]
    {
        let path = path.as_ref();
        macos::trash(path, &std::path::absolute(path)?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "system trash is unsupported on this platform",
        ))
    }
}
