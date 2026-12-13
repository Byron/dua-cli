use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;

#[test]
fn removes_reserved_metadata_if_the_rename_fails() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let top = fixture.path().canonicalize()?;
    let original = top.join("item");
    fs::write(&original, b"contents")?;
    let source = Source::open(&original)?;
    let dir = sys::openat(CWD, &top, DIRECTORY, Mode::empty())?;
    let trash = Trash::open(&source, top.join("Trash"), &dir, OsStr::new("Trash"))?;

    fs::remove_file(&original)?;
    let error = trash.move_from(&source, &original).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(fs::read_dir(top.join("Trash/info"))?.next().is_none());
    assert!(fs::read_dir(top.join("Trash/files"))?.next().is_none());
    Ok(())
}

#[test]
fn uses_sticky_shared_volume_trash() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let top = fixture.path().canonicalize()?;
    let shared = top.join(".Trash");
    fs::create_dir(&shared)?;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777))?;

    let uid = geteuid().as_raw().to_string();
    let private = shared.join(uid);
    let item = trash_on_fixture_volume(&top)?;
    assert_eq!(item.trashed_path, private.join("files/item"));
    assert_eq!(private.metadata()?.mode() & 0o077, 0);
    Ok(())
}

#[test]
fn falls_back_when_shared_volume_trash_is_a_symlink_or_not_sticky() -> io::Result<()> {
    for shared_is_symlink in [false, true] {
        let fixture = tempfile::tempdir()?;
        let top = fixture.path().canonicalize()?;
        let shared = top.join(".Trash");
        let shared_directory = if shared_is_symlink {
            let target = top.join("symlink-target");
            fs::create_dir(&target)?;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o1777))?;
            symlink(&target, &shared)?;
            target
        } else {
            fs::create_dir(&shared)?;
            shared
        };

        let uid = geteuid().as_raw();
        let private = top.join(format!(".Trash-{uid}"));
        let item = trash_on_fixture_volume(&top)?;
        assert_eq!(item.trashed_path, private.join("files/item"));
        assert_eq!(private.metadata()?.mode() & 0o077, 0);
        assert!(fs::read_dir(shared_directory)?.next().is_none());
    }
    Ok(())
}

#[test]
fn refuses_to_move_entries_between_the_two_volume_trashes() -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let top = fixture.path().canonicalize()?;
    let directory = sys::openat(CWD, &top, DIRECTORY, Mode::empty())?;
    let uid = geteuid().as_raw().to_string();
    let shared = top.join(".Trash");
    fs::create_dir(&shared)?;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777))?;

    for store in [shared.join(&uid), top.join(format!(".Trash-{uid}"))] {
        fs::create_dir(&store)?;
        let original = store.join("keep");
        fs::write(&original, b"contents")?;
        let source = Source::open(&original)?;
        assert_eq!(
            volume_trash(&source, &top, &directory).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(original)?, b"contents");
    }
    Ok(())
}

#[test]
fn discovers_the_top_of_a_mounted_filesystem() -> io::Result<()> {
    let procfs = Path::new("/proc");
    let Ok(metadata) = procfs.metadata() else {
        return Ok(());
    };
    let entry = procfs.join("self/status");
    if metadata.dev() == fs::metadata("/")?.dev() || !entry.try_exists()? {
        return Ok(());
    }

    let source = Source::open(&entry)?;
    let (top, directory) = source.mount_top()?;
    assert_eq!(top, procfs);
    assert_eq!(sys::fstat(&directory)?.st_ino, metadata.ino());
    Ok(())
}

fn trash_on_fixture_volume(top: &Path) -> io::Result<TrashedItem> {
    let subdirectory = top.join("directory #1");
    fs::create_dir(&subdirectory)?;
    let original_path = subdirectory.join("item");
    fs::write(&original_path, b"payload")?;
    let source = Source::open(&original_path)?;
    let top_dir = sys::openat(CWD, top, DIRECTORY, Mode::empty())?;

    let item = volume_trash(&source, top, &top_dir)?;
    assert_eq!(item.original_path, original_path);
    assert!(!item.original_path.try_exists()?);
    assert_eq!(fs::read(&item.trashed_path)?, b"payload");
    let trash = item.trashed_path.parent().unwrap().parent().unwrap();
    let info = fs::read_to_string(trash.join("info/item.trashinfo"))?;
    assert_eq!(info.lines().nth(1), Some("Path=directory%20%231/item"));
    Ok(item)
}
