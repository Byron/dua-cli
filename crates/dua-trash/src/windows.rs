#![allow(unsafe_code)]

use std::{
    ffi::OsString,
    fs::OpenOptions,
    io,
    marker::PhantomData,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    thread,
};

use windows::{
    Win32::{
        Foundation::{HANDLE, MAX_PATH, RPC_E_CHANGED_MODE},
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
            GetFinalPathNameByHandleW,
        },
        System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
        UI::Shell::{
            BHID_Transfer, FOLDERID_RecycleBinFolder, IShellItem, ITransferSource, KF_FLAG_DEFAULT,
            SHCreateItemFromParsingName, SHGetKnownFolderItem, SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, PCWSTR},
};

use crate::TrashedItem;

pub(super) fn trash(path: &Path) -> io::Result<TrashedItem> {
    let original_path = original_path(path)?;
    match Apartment::enter() {
        Ok(_apartment) => recycle(original_path),
        Err(error) if error == RPC_E_CHANGED_MODE => thread::Builder::new()
            .spawn(move || {
                let _apartment = Apartment::enter().map_err(com_error)?;
                recycle(original_path)
            })?
            .join()
            .map_err(|_| io::Error::other("Windows Recycle Bin worker panicked"))?,
        Err(error) => Err(com_error(error)),
    }
}

fn original_path(path: &Path) -> io::Result<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // The Shell recycles whole entries. A colon outside the drive prefix can name a stream.
    if path.components().any(|component| {
        matches!(component, Component::Normal(name) if name.as_encoded_bytes().contains(&b':'))
    }) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let directory_required = [b"\\".as_slice(), b"/", b"\\.", b"/."]
        .iter()
        .any(|suffix| bytes.ends_with(suffix));
    let path = std::path::absolute(path)?;
    if !matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    ) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    if path.file_name().is_none() {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    // Open the entry itself, including a dangling link. The handle gives us the filesystem's
    // spelling and resolves aliases in parent directories without following the final link.
    let entry = OpenOptions::new()
        .access_mode(0)
        .custom_flags((FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS).0)
        .open(path.components().as_path())?;
    if directory_required && !entry.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }

    let mut buffer = vec![0; MAX_PATH as usize];
    loop {
        // SAFETY: The file handle is live and the binding uses the slice length as capacity.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(entry.as_raw_handle()),
                &mut buffer,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < buffer.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..len])));
        }
        buffer.resize(len, 0);
    }
}

fn recycle(original_path: PathBuf) -> io::Result<TrashedItem> {
    let mut components = original_path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(io::ErrorKind::Unsupported.into());
    };
    if !matches!(prefix.kind(), Prefix::VerbatimDisk(_)) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    // Shell parsing requires ordinary drive paths. Some verbatim names would change meaning.
    if components.any(|component| {
        matches!(component, Component::Normal(name) if name.as_encoded_bytes().ends_with(b".") || name.as_encoded_bytes().ends_with(b" "))
    }) {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let name: Vec<u16> = original_path
        .as_os_str()
        .encode_wide()
        .skip(4)
        .chain([0])
        .collect();

    // SAFETY: COM is initialized on this thread. The parsing name is a live UTF-16 string
    // with a trailing NUL. All COM objects and the returned string stay on this thread.
    let recycled = unsafe {
        let recycle_item = || {
            let source: IShellItem = SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None)?;
            let bin: IShellItem =
                SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
            let transfer: ITransferSource =
                source.GetParent()?.BindToHandler(None, &BHID_Transfer)?;
            // Request recycling explicitly, with the system Recycle Bin as the destination.
            transfer.RecycleItem(&source, &bin, 0)
        };
        recycle_item().map_err(io::Error::other)?
    };
    let missing_path = "Windows recycled the item without returning an absolute path";
    // SAFETY: The recycled item is still live in the calling COM apartment.
    let name = unsafe { recycled.GetDisplayName(SIGDN_FILESYSPATH) }
        .map_err(|error| io::Error::other(format!("{missing_path}: {error}")))?;
    if name.is_null() {
        return Err(io::Error::other(missing_path));
    }
    // SAFETY: GetDisplayName returns a NUL-terminated string allocated with CoTaskMemAlloc.
    let trashed_path = unsafe {
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.as_ptr().cast()));
        path
    };
    if !trashed_path.is_absolute() {
        return Err(io::Error::other(missing_path));
    }
    Ok(TrashedItem {
        original_path,
        trashed_path,
    })
}

struct Apartment(PhantomData<*mut ()>);

impl Apartment {
    fn enter() -> Result<Self, HRESULT> {
        // SAFETY: A successful initialization is balanced by Drop on this thread.
        let result =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        result.ok().map(|()| Self(PhantomData)).map_err(|_| result)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: This guard was created after successful initialization on the same thread.
        unsafe { CoUninitialize() };
    }
}

fn com_error(error: HRESULT) -> io::Error {
    io::Error::other(windows::core::Error::from(error))
}
