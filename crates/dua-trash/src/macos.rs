use std::{
    fs, io,
    path::{Path, PathBuf},
};

use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::{NSFileManager, NSURL};

use crate::TrashedItem;

pub(super) fn trash(input: &Path, absolute_path: &Path) -> io::Result<TrashedItem> {
    let bytes = input.as_os_str().as_encoded_bytes();
    let directory_required = bytes.ends_with(b"/") || bytes.ends_with(b"/.");

    autoreleasepool(|_| {
        let url = original_url(absolute_path, directory_required)?;
        let original_path = file_path(&url)
            .ok_or_else(|| io::Error::other("macOS could not return the item's original path"))?;
        let mut resulting_url = None;
        NSFileManager::new()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut resulting_url))
            .map_err(|error| io::Error::other(error.to_string()))?;
        let trashed_path = resulting_url
            .and_then(|url| file_path(&url))
            .ok_or_else(|| {
                io::Error::other("macOS moved the item to Trash without returning its path")
            })?;
        Ok(TrashedItem {
            original_path,
            trashed_path,
        })
    })
}

fn original_url(path: &Path, directory_required: bool) -> io::Result<Retained<NSURL>> {
    // Foundation's initializer can reject reserved paths by returning nil.
    let entry = fs::symlink_metadata(path.components().as_path())?;
    // Foundation strips trailing slashes and `/.`, which require a directory.
    if directory_required && !entry.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let url = NSURL::from_file_path(path)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid file path"))?;
    // Foundation resolves the filesystem entry, including its actual name and symlink identity.
    url.fileReferenceURL()
        .and_then(|reference| reference.filePathURL())
        .ok_or_else(|| io::Error::other("macOS could not resolve the item's original location"))
}

fn file_path(url: &NSURL) -> Option<PathBuf> {
    // Preserve the URL's Unicode spelling, which the filesystem representation decomposes.
    url.path().map(|path| PathBuf::from(path.to_string()))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn path_through_a_firmlink_resolves_to_the_requested_entry() -> io::Result<()> {
        let path = Path::new("/System/Volumes/Data/Users/../System");
        if path.try_exists()? {
            let requested = path.symlink_metadata()?;
            let resolved = autoreleasepool(|_| {
                let url = original_url(path, false)?;
                file_path(&url).unwrap().symlink_metadata()
            })?;
            assert_eq!(
                (requested.dev(), requested.ino()),
                (resolved.dev(), resolved.ino())
            );
        }
        Ok(())
    }

    #[test]
    fn keeps_the_names_of_distinct_hard_links() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        let first = root.join("first");
        let second = root.join("second");
        fs::write(&first, [])?;
        fs::hard_link(&first, &second)?;

        autoreleasepool(|_| {
            let first_url = original_url(&first, false)?;
            let second_url = original_url(&second, false)?;
            assert_eq!(file_path(&first_url).as_deref(), Some(first.as_path()));
            assert_eq!(file_path(&second_url).as_deref(), Some(second.as_path()));
            Ok(())
        })
    }
}
