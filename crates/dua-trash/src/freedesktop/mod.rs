use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Path, PathBuf},
};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_encode};
use rustix::{
    fs::{self as sys, AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, StatxFlags},
    io::{Errno, fcntl_dupfd_cloexec},
    process::geteuid,
};

use crate::TrashedItem;

#[cfg(test)]
mod tests;

const DIRECTORY: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
const INFO_SUFFIX: &str = ".trashinfo";
const PATH_ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub(super) fn trash(input: &Path) -> io::Result<TrashedItem> {
    let source = Source::open(input)?;
    if let Some(data_home) = dirs::data_dir().filter(|path| path.is_absolute())
        && let Some(home) = home_trash(&source, &data_home)?
    {
        return home.move_from(&source, &source.path);
    }

    let (top, dir) = source.mount_top()?;
    volume_trash(&source, top, &dir)
}

fn volume_trash(source: &Source, top: &Path, dir: &OwnedFd) -> io::Result<TrashedItem> {
    // SMB mounts can present a synthetic local uid without providing isolation
    // between numeric users on the server.
    const SMB_SUPER_MAGIC: u32 = 0x517B;
    const CIFS_SUPER_MAGIC: u32 = 0xFF53_4D42;
    const SMB2_SUPER_MAGIC: u32 = 0xFE53_4D42;
    // The kernel's filesystem magic is a bit pattern even on signed ABIs.
    #[allow(clippy::cast_sign_loss)]
    let magic = sys::fstatfs(dir)?.f_type as u32;
    if matches!(magic, SMB_SUPER_MAGIC | CIFS_SUPER_MAGIC | SMB2_SUPER_MAGIC) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this mount does not support per-user trash",
        ));
    }

    let name = format!(".Trash-{}", geteuid().as_raw());
    let shared = top.join(".Trash");
    let fallback = top.join(&name);
    for path in [&shared, &fallback] {
        source.check_trash_path(path)?;
        let name = path.file_name().expect("trash directory has a name");
        // Include the spelling already stored by a case-insensitive filesystem.
        if let Ok(existing) = sys::openat(dir, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty())
            && let Ok(actual) = fs::read_link(proc_fd("fd", &existing))
        {
            source.check_trash_path(&actual)?;
        }
    }
    let original = source.path.strip_prefix(top).expect("ancestor of source");
    let shared = shared_trash(source, top, dir).and_then(|trash| trash.move_from(source, original));
    if let Ok(item) = shared {
        return Ok(item);
    }
    Trash::open(source, fallback, dir, OsStr::new(&name))?.move_from(source, original)
}

struct Source {
    path: PathBuf,
    parent: OwnedFd,
    mount: u64,
    directory_required: bool,
}

impl Source {
    fn open(input: &Path) -> io::Result<Self> {
        let bytes = input.as_os_str().as_bytes();
        let directory_required = bytes.ends_with(b"/") || bytes.ends_with(b"/.");
        let absolute = std::path::absolute(input)?;
        // Evaluate traversal and aliases in the parent, leaving the last entry
        // intact, including dangling symlinks.
        let path = if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) {
            parent.canonicalize()?.join(name)
        } else {
            absolute.canonicalize()?
        };
        let Some(parent_path) = path.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot trash /",
            ));
        };
        let parent = sys::openat(CWD, parent_path, DIRECTORY, Mode::empty())?;
        let name = path.file_name().expect("source has a parent");
        let entry = sys::openat(
            &parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if directory_required && !FileType::from_raw_mode(sys::fstat(&entry)?.st_mode).is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }

        let mount = mount_id(&parent)?;
        if mount_id(&entry)? != mount {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "cannot trash a mount point",
            ));
        }
        // The kernel supplies the stored spelling on case-insensitive mounts.
        let actual_parent = fs::read_link(proc_fd("fd", &parent)).ok();
        let path = fs::read_link(proc_fd("fd", &entry))
            .ok()
            .filter(|actual| {
                actual.parent() == Some(actual_parent.as_deref().unwrap_or(parent_path))
            })
            .filter(|actual| !actual.as_os_str().as_bytes().ends_with(b" (deleted)"))
            .unwrap_or(path);
        Ok(Self {
            path,
            parent,
            mount,
            directory_required,
        })
    }

    fn mount_top(&self) -> io::Result<(&Path, OwnedFd)> {
        let mut path = self.path.parent().expect("source has a parent");
        let mut dir = fcntl_dupfd_cloexec(&self.parent, 0)?;
        while let Some(ancestor) = path.parent() {
            let parent = sys::openat(&dir, "..", DIRECTORY, Mode::empty())?;
            if mount_id(&parent)? != self.mount {
                break;
            }
            path = ancestor;
            dir = parent;
        }
        Ok((path, dir))
    }

    fn check_trash_path(&self, root: &Path) -> io::Result<()> {
        if self.path.starts_with(root) || root.starts_with(&self.path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot trash an entry inside or containing its trash directory",
            ));
        }
        Ok(())
    }
}

fn mount_id(fd: &OwnedFd) -> io::Result<u64> {
    // Device numbers can be identical across bind mounts, which still cannot
    // rename entries to each other.
    if let Ok(stat) = sys::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        && stat.stx_mask & StatxFlags::MNT_ID.bits() != 0
    {
        return Ok(stat.stx_mnt_id);
    }
    // Older kernels expose the same mount ID through procfs.
    let info = fs::read_to_string(proc_fd("fdinfo", fd))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| io::Error::other("could not determine mount ID"))
}

fn proc_fd(directory: &str, fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/{directory}/{}", fd.as_raw_fd()))
}

fn home_trash(source: &Source, data_home: &Path) -> io::Result<Option<Trash>> {
    // Find the mount without creating a home trash for an unrelated volume.
    for ancestor in data_home.ancestors() {
        let base = match sys::openat(CWD, ancestor, DIRECTORY, Mode::empty()) {
            Ok(base) => base,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::ACCESS) => continue,
            Err(err) => return Err(err.into()),
        };
        if mount_id(&base)? != source.mount {
            return Ok(None);
        }

        let relative = data_home
            .strip_prefix(ancestor)
            .expect("ancestor of data home");
        let path = ancestor.canonicalize()?.join(relative);
        source.check_trash_path(&path.join("Trash"))?;
        fs::create_dir_all(&path)?;
        let path = path.canonicalize()?;
        let base = sys::openat(CWD, &path, DIRECTORY, Mode::empty())?;
        return Trash::open(source, path.join("Trash"), &base, OsStr::new("Trash")).map(Some);
    }
    Err(io::Error::other(
        "could not determine the home trash location",
    ))
}

fn shared_trash(source: &Source, top: &Path, top_dir: &OwnedFd) -> io::Result<Trash> {
    let path = top.join(".Trash");
    let shared = match sys::openat(
        top_dir,
        ".Trash",
        DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(shared) => shared,
        Err(err) => {
            if err == Errno::NOTDIR {
                log::warn!("{} is not a real directory", path.display());
            }
            return Err(err.into());
        }
    };
    if !Mode::from_raw_mode(sys::fstat(&shared)?.st_mode).contains(Mode::SVTX) {
        log::warn!("{} has no sticky bit", path.display());
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let uid = geteuid().as_raw().to_string();
    Trash::open(source, path.join(&uid), &shared, OsStr::new(&uid))
}

struct Trash {
    path: PathBuf,
    files: OwnedFd,
    info: OwnedFd,
}

impl Trash {
    fn open(source: &Source, path: PathBuf, parent: &OwnedFd, name: &OsStr) -> io::Result<Self> {
        source.check_trash_path(&path)?;
        let root = private_dir(parent, name, source.mount)?;
        let path = fs::read_link(proc_fd("fd", &root)).unwrap_or(path);
        source.check_trash_path(&path)?;
        let files = private_dir(&root, OsStr::new("files"), source.mount)?;
        let info = private_dir(&root, OsStr::new("info"), source.mount)?;
        Ok(Self { path, files, info })
    }

    fn move_from(&self, source: &Source, original: &Path) -> io::Result<TrashedItem> {
        let name = source.path.file_name().expect("source has a parent");
        let mut rename_from = name.to_owned();
        if source.directory_required {
            // Ask the kernel to enforce this even if the entry changes after open.
            rename_from.push("/");
        }
        let max_payload = sys::fstatvfs(&self.files)?.f_namemax as usize;
        let max_info = sys::fstatvfs(&self.info)?.f_namemax as usize;
        let max_name = max_payload.min(max_info.saturating_sub(INFO_SUFFIX.len()));
        let path = percent_encode(original.as_os_str().as_bytes(), PATH_ESCAPE);
        let now = jiff::Zoned::now();
        let date = now.strftime("%Y-%m-%dT%H:%M:%S");
        let record = format!("[Trash Info]\nPath={path}\nDeletionDate={date}\n");

        for index in 0_u64.. {
            let candidate = candidate_name(name, index, max_name)?;
            let mut info_name = candidate.clone();
            info_name.push(INFO_SUFFIX);
            // Reserve the pair by creating its metadata exclusively, as other
            // implementations may be trashing to the same directory.
            let mut info = match sys::openat(
                &self.info,
                &info_name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            ) {
                Ok(file) => File::from(file),
                Err(Errno::EXIST) => continue,
                Err(err) => return Err(err.into()),
            };
            let written = info.write_all(record.as_bytes());
            drop(info);
            let moved = written.and_then(|()| {
                // An orphaned payload can still occupy our reserved name.
                sys::renameat_with(
                    &source.parent,
                    &rename_from,
                    &self.files,
                    &candidate,
                    RenameFlags::NOREPLACE,
                )
                .map_err(io::Error::from)
            });
            match moved {
                Ok(()) => {
                    return Ok(TrashedItem {
                        original_path: source.path.clone(),
                        trashed_path: self.path.join("files").join(candidate),
                    });
                }
                Err(err) => {
                    sys::unlinkat(&self.info, &info_name, AtFlags::empty())?;
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(err);
                    }
                }
            }
        }
        unreachable!("unbounded range")
    }
}

fn private_dir(parent: &OwnedFd, name: &OsStr, mount: u64) -> io::Result<OwnedFd> {
    if mount_id(parent)? != mount {
        return Err(Errno::XDEV.into());
    }
    match sys::mkdirat(parent, name, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(err) => return Err(err.into()),
    }
    let dir = sys::openat(parent, name, DIRECTORY | OFlags::NOFOLLOW, Mode::empty())?;
    let stat = sys::fstat(&dir)?;
    if stat.st_uid != geteuid().as_raw()
        || Mode::from_raw_mode(stat.st_mode).intersects(Mode::WGRP | Mode::WOTH)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "trash directory {} is not private to the current user",
                Path::new(name).display()
            ),
        ));
    }
    if mount_id(&dir)? != mount {
        return Err(Errno::XDEV.into());
    }
    Ok(dir)
}

fn candidate_name(name: &OsStr, index: u64, max_len: usize) -> io::Result<OsString> {
    let suffix = if index == 0 {
        String::new()
    } else {
        format!(".{index}")
    };
    let Some(prefix_len) = max_len.checked_sub(suffix.len()).filter(|len| *len > 0) else {
        return Err(Errno::NAMETOOLONG.into());
    };
    let bytes = name.as_bytes();
    let mut end = prefix_len.min(bytes.len());
    if let Some(text) = name.to_str() {
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
    let mut candidate = bytes[..end].to_vec();
    if matches!(candidate.as_slice(), b"" | b"." | b"..") {
        candidate.clear();
        candidate.push(b'_');
    }
    candidate.extend_from_slice(suffix.as_bytes());
    Ok(OsString::from_vec(candidate))
}
