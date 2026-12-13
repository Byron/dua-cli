#![cfg(windows)]

use std::{fs, io, os::windows::fs::symlink_file, path::Path};

use dua_trash::TrashedItem;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

#[test]
#[ignore = "uses the account's Windows Recycle Bin"]
fn returns_distinct_trash_paths_for_files_with_the_same_name() -> io::Result<()> {
    let fixture = tempfile::tempdir_in(".")?;
    let relative = Path::new(fixture.path().file_name().unwrap());
    let name = format!("{}-Résumé #%.txt", relative.display());
    fs::create_dir(relative.join("second"))?;
    let first = relative.join(&name);
    let second = relative.join("second").join(&name);
    fs::write(&first, b"first")?;
    fs::write(&second, b"second")?;

    let alternate_case = first.with_file_name(name.to_lowercase());
    let first_request = if alternate_case.try_exists()? {
        &alternate_case
    } else {
        &first
    };
    assert!(dua_trash::is_supported());
    let first_item = dua_trash::trash(first_request)?;
    let second_item = dua_trash::trash(&second);
    let first_restore = restore_from_bin(&first_item, &first);
    let second_item = second_item?;
    let second_restore = restore_from_bin(&second_item, &second);
    first_restore?;
    second_restore?;

    assert_ne!(first_item.trashed_path, second_item.trashed_path);
    assert_eq!(fs::read(first)?, b"first");
    assert_eq!(fs::read(second)?, b"second");
    Ok(())
}

#[test]
#[ignore = "uses the account's Windows Recycle Bin"]
fn returns_paths_to_restore_a_nonempty_directory() -> io::Result<()> {
    let fixture = tempfile::tempdir_in(".")?;
    let directory = fixture.path().join(fixture.path().file_name().unwrap());
    let contents = directory.join("nested/contents.txt");
    fs::create_dir_all(contents.parent().unwrap())?;
    fs::write(&contents, b"directory contents")?;

    let item = dua_trash::trash(&directory)?;
    restore_from_bin(&item, &directory)?;

    assert_eq!(fs::read(contents)?, b"directory contents");
    Ok(())
}

#[test]
#[ignore = "uses the account's Windows Recycle Bin and needs symlink privileges"]
fn trashes_the_named_link_without_resolving_it() -> io::Result<()> {
    const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;

    let fixture = tempfile::tempdir_in(".")?;
    let target = fixture.path().join("target.txt");
    let link = fixture.path().join(fixture.path().file_name().unwrap());
    fs::write(&target, b"keep")?;
    match symlink_file("target.txt", &link) {
        Ok(()) => {}
        Err(err) if err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => return Ok(()),
        Err(err) => return Err(err),
    }

    let item = dua_trash::trash(&link)?;
    let trashed_link = fs::read_link(&item.trashed_path);
    restore_from_bin(&item, &link)?;

    assert_eq!(trashed_link?, Path::new("target.txt"));
    assert_eq!(fs::read_link(&link)?, Path::new("target.txt"));
    assert_eq!(fs::read(target)?, b"keep");
    Ok(())
}

#[test]
#[ignore = "uses the account's Windows Recycle Bin"]
fn trashes_from_a_multithreaded_com_apartment() -> io::Result<()> {
    let fixture = tempfile::tempdir_in(".")?;
    let file = fixture.path().join(fixture.path().file_name().unwrap());
    fs::write(&file, b"contents")?;

    // SAFETY: A successful initialization is balanced below on the same thread.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(io::Error::other)?;
    let item = dua_trash::trash(&file);
    // SAFETY: COM was initialized on this test thread above.
    unsafe { CoUninitialize() };

    restore_from_bin(&item?, &file)?;
    assert_eq!(fs::read(file)?, b"contents");
    Ok(())
}

#[test]
fn reports_invalid_and_missing_paths() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let victim = fixture.path().join("keep.txt");
    fs::write(&victim, b"keep")?;

    for invalid in [
        Path::new("").to_owned(),
        fixture.path().join("keep.txt\0ignore"),
        fixture.path().join("keep.txt:stream"),
    ] {
        assert_eq!(
            dua_trash::trash(&invalid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "unexpected error for {invalid:?}"
        );
    }
    assert_eq!(
        dua_trash::trash(fixture.path().join("missing.txt"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    for directory_path in [victim.join(""), victim.join(".")] {
        assert_eq!(
            dua_trash::trash(&directory_path).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
    }
    assert_eq!(fs::read(victim)?, b"keep");
    Ok(())
}

fn restore_from_bin(item: &TrashedItem, original: &Path) -> io::Result<()> {
    assert!(item.trashed_path.is_absolute());
    assert!(matches!(
        original.symlink_metadata(),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ));
    let bin = item.trashed_path.ancestors().nth(2).unwrap();
    assert!(
        bin.file_name()
            .unwrap()
            .eq_ignore_ascii_case("$Recycle.Bin")
    );

    // A direct rename leaves the Recycle Bin's companion metadata file behind.
    let name = item.trashed_path.file_name().unwrap().to_str().unwrap();
    let suffix = name.strip_prefix("$R").unwrap();
    let metadata = item.trashed_path.with_file_name(format!("$I{suffix}"));
    assert!(metadata.is_file());
    fs::rename(&item.trashed_path, original)?;
    fs::remove_file(metadata)?;

    assert!(item.original_path.is_absolute());
    assert_eq!(item.original_path.file_name(), original.file_name());
    assert_eq!(
        item.original_path.parent().unwrap().canonicalize()?,
        original.parent().unwrap().canonicalize()?
    );
    Ok(())
}
