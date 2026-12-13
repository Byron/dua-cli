#[cfg(target_os = "macos")]
mod macos {
    use std::{fs, io, os::unix::fs::symlink, path};

    #[test]
    #[ignore = "uses the account's macOS Trash"]
    fn returns_distinct_trash_paths_for_files_with_the_same_name() -> io::Result<()> {
        let fixture = tempfile::tempdir_in(".")?;
        let relative_dir = path::Path::new(fixture.path().file_name().unwrap());
        let filename = format!("{}-Résumé #%.txt", relative_dir.display());
        let first = relative_dir.join(&filename);
        let second_dir = relative_dir.join("second");
        fs::create_dir(&second_dir)?;
        let second = second_dir.join(&filename);
        fs::write(&first, b"first")?;
        fs::write(&second, b"second")?;
        let first_original = first.canonicalize()?;
        let second_original = second.canonicalize()?;
        let alternate_case = first.with_file_name(filename.to_lowercase());
        let first_request = if alternate_case.try_exists()? {
            &alternate_case
        } else {
            &first
        };

        assert!(dua_trash::is_supported());
        let first_item = dua_trash::trash(first_request)?;
        let second_item = dua_trash::trash(&second)?;
        assert_ne!(first_item.trashed_path, second_item.trashed_path);

        for (item, contents) in [(&first_item, &b"first"[..]), (&second_item, &b"second"[..])] {
            assert!(item.trashed_path.is_absolute());
            assert!(!item.original_path.try_exists()?);
            fs::rename(&item.trashed_path, &item.original_path)?;
            assert_eq!(fs::read(&item.original_path)?, contents);
        }
        assert_eq!(first_item.original_path, first_original);
        assert_eq!(second_item.original_path, second_original);
        Ok(())
    }

    #[test]
    #[ignore = "uses the account's macOS Trash"]
    fn returns_paths_to_restore_a_nonempty_directory() -> io::Result<()> {
        let source = tempfile::tempdir()?;
        fs::write(source.path().join(".hidden"), b"directory contents")?;
        let original = source.path().canonicalize()?;
        let through_parent = source
            .path()
            .join("..")
            .join(source.path().file_name().unwrap())
            .join("");
        let nested = source.path().join("nested");
        fs::create_dir(&nested)?;

        for path in [through_parent, nested.join("..")] {
            let item = dua_trash::trash(path)?;
            assert!(item.trashed_path.is_absolute());
            assert!(!original.try_exists()?);
            let restored = fs::rename(&item.trashed_path, &item.original_path);
            if restored.is_err() {
                fs::rename(&item.trashed_path, &original)?;
            }
            restored?;
            assert_eq!(item.original_path, original);
            assert_eq!(
                fs::read(source.path().join(".hidden"))?,
                b"directory contents"
            );
        }
        Ok(())
    }

    #[test]
    fn reports_invalid_and_missing_paths() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let victim = fixture.path().join("keep");
        fs::write(&victim, b"keep")?;

        assert_eq!(
            dua_trash::trash(fixture.path().join("keep\0ignore"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(dua_trash::trash(fixture.path().join("missing")).is_err());
        assert!(matches!(
            dua_trash::trash("/.file/id=0.0").unwrap_err().kind(),
            io::ErrorKind::NotADirectory | io::ErrorKind::NotFound
        ));
        let invalid_parent = dua_trash::trash(victim.join("../keep"));
        if let Ok(item) = &invalid_parent {
            fs::rename(&item.trashed_path, &victim)?;
        }
        assert_eq!(
            invalid_parent.unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(fs::read(victim)?, b"keep");
        Ok(())
    }

    #[test]
    #[ignore = "uses the account's macOS Trash"]
    fn trashes_the_named_link_without_resolving_it() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let nested = fixture.path().join("target/nested");
        fs::create_dir_all(&nested)?;
        symlink(&nested, fixture.path().join("alias"))?;
        let filename = fixture.path().file_name().unwrap();
        let target = fixture.path().join("target/keep");
        fs::write(&target, b"keep")?;
        let link = fixture.path().join("target").join(filename);
        symlink("keep", &link)?;
        let apparent_path = fixture.path().join("alias/..").join(filename);

        let item = dua_trash::trash(&apparent_path)?;
        assert!(!item.original_path.try_exists()?);
        let trashed_link = fs::read_link(&item.trashed_path);
        fs::rename(item.trashed_path, item.original_path)?;
        assert_eq!(trashed_link?, path::Path::new("keep"));
        assert_eq!(fs::read(target)?, b"keep");
        assert_eq!(fs::read_link(link)?, path::Path::new("keep"));
        Ok(())
    }

    #[test]
    fn directory_paths_cannot_trash_a_file_or_link() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let filename = fixture.path().file_name().unwrap().to_str().unwrap();
        let file = fixture.path().join(filename);
        fs::write(&file, b"keep")?;
        let link = fixture.path().join(format!("{filename}-link"));
        symlink(fixture.path(), &link)?;

        for directory_path in [file.join(""), file.join("."), link.join("")] {
            assert_eq!(
                dua_trash::trash(&directory_path).unwrap_err().kind(),
                io::ErrorKind::NotADirectory,
            );
        }
        assert_eq!(fs::read(&file)?, b"keep");
        assert_eq!(fs::read_link(&link)?, fixture.path());
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn reports_trashing_as_unsupported() {
    assert!(!dua_trash::is_supported());
    assert_eq!(
        dua_trash::trash("").unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
}
