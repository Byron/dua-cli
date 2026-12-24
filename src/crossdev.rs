use std::{io, path::Path};

/// Return the device of the filesystem entry at `path`.
///
/// Symlinks aren't followed as the walker doesn't follow them either, so it is their own device that
/// entries are compared to.
#[cfg(unix)]
pub fn init(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    path.symlink_metadata().map(|m| m.dev())
}

#[cfg(unix)]
pub fn is_same_device(device_id: u64, metadata: &dua_core::Metadata) -> bool {
    #[cfg(not(target_os = "macos"))]
    use std::os::unix::fs::MetadataExt;

    metadata.dev() == device_id
}

#[cfg(not(unix))]
pub fn is_same_device<T>(_device_id: u64, _meta: &T) -> bool {
    true
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
pub fn init(_path: &Path) -> io::Result<u64> {
    Ok(0)
}
