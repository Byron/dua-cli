#![cfg(target_os = "linux")]

use std::{
    env,
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Barrier},
    thread,
};

#[test]
fn writes_trash_info() -> io::Result<()> {
    with_fixture("writes_trash_info", None, |root| {
        assert!(dua_trash::is_supported());
        let name = OsStr::from_bytes(b"r\xc3\xa9sum\xc3\xa9 #%.\xff\n");
        fs::write(name, b"contents")?;

        let timezone = jiff::tz::TimeZone::fixed(jiff::tz::offset(9));
        let now = || {
            jiff::Timestamp::now()
                .to_zoned(timezone.clone())
                .strftime("%Y-%m-%dT%H:%M:%S")
                .to_string()
        };
        let before = now();
        let item = dua_trash::trash(name)?;
        let after = now();
        assert_eq!(item.original_path, root.join(name));
        assert_eq!(
            item.trashed_path.parent(),
            Some(root.join("data/Trash/files").as_path())
        );
        assert!(!item.original_path.try_exists()?);
        assert_eq!(fs::read(&item.trashed_path)?, b"contents");

        let metadata = fs::read_to_string(info_path(&item))?;
        let mut lines = metadata.lines();
        assert_eq!(lines.next(), Some("[Trash Info]"));
        let encoded_path = lines.next().unwrap().strip_prefix("Path=").unwrap();
        assert!(encoded_path.starts_with('/'));
        assert!(encoded_path.ends_with("/r%C3%A9sum%C3%A9%20%23%25.%FF%0A"));
        let date = lines.next().unwrap().strip_prefix("DeletionDate=").unwrap();
        assert!(lines.next().is_none());
        assert_eq!(date.len(), 19);
        assert!((before.as_str()..=after.as_str()).contains(&date));
        Ok(())
    })
}

#[test]
fn avoids_payload_and_info_collisions() -> io::Result<()> {
    with_fixture("avoids_payload_and_info_collisions", None, |root| {
        fs::write("setup", [])?;
        let setup = dua_trash::trash("setup")?;
        let payloads = setup.trashed_path.parent().unwrap();
        let orphan_payload = payloads.join("same-name");
        let orphan_info = payloads
            .with_file_name("info")
            .join("metadata-only.trashinfo");
        fs::write(&orphan_payload, b"orphan payload")?;
        fs::write(&orphan_info, b"orphan info")?;
        fs::write("metadata-only", b"its own payload")?;
        let item = dua_trash::trash("metadata-only")?;
        assert_eq!(fs::read(&item.trashed_path)?, b"its own payload");
        assert_ne!(info_path(&item), orphan_info);
        assert_eq!(fs::read(orphan_info)?, b"orphan info");

        let sources = (0u8..4)
            .map(|index| {
                let dir = root.join(format!("source-{index}"));
                fs::create_dir(&dir)?;
                let source = dir.join("same-name");
                fs::write(&source, [index])?;
                Ok((source, index))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let barrier = Arc::new(Barrier::new(sources.len()));
        let workers = sources
            .into_iter()
            .map(|(source, index)| {
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || -> io::Result<_> {
                    barrier.wait();
                    Ok((dua_trash::trash(&source)?, source, index))
                })
            })
            .collect::<Vec<_>>();

        for worker in workers {
            let (item, source, index) = worker.join().unwrap()?;
            assert_eq!(item.original_path, source);
            assert!(!source.try_exists()?);
            assert_eq!(fs::read(&item.trashed_path)?, [index]);
            let info = fs::read_to_string(info_path(&item))?;
            assert!(
                info.lines()
                    .nth(1)
                    .unwrap()
                    .ends_with(&format!("/source-{index}/same-name"))
            );
        }
        assert_eq!(fs::read(orphan_payload)?, b"orphan payload");
        Ok(())
    })
}

#[test]
fn restores_links_and_directories() -> io::Result<()> {
    with_fixture("restores_links_and_directories", None, |root| {
        fs::create_dir_all("real/nested")?;
        fs::write("real/nested/.hidden", b"contents")?;
        symlink("real/nested", "alias")?;
        symlink("missing-target", "real/link")?;

        let item = dua_trash::trash("alias/../link")?;
        assert_eq!(item.original_path, root.join("real/link"));
        assert_eq!(
            item.original_path.symlink_metadata().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fs::read_link(&item.trashed_path)?,
            Path::new("missing-target")
        );
        fs::rename(&item.trashed_path, &item.original_path)?;

        for path in ["real/nested/..", "real/", "real/."] {
            let item = dua_trash::trash(path)?;
            assert_eq!(item.original_path, root.join("real"));
            assert!(!item.original_path.try_exists()?);
            fs::rename(&item.trashed_path, &item.original_path)?;
        }
        assert_eq!(fs::read("real/nested/.hidden")?, b"contents");
        assert_eq!(fs::read_link("real/link")?, Path::new("missing-target"));
        Ok(())
    })
}

#[test]
fn rejects_invalid_paths() -> io::Result<()> {
    with_fixture("rejects_invalid_paths", None, |root| {
        fs::create_dir("data")?;
        fs::write("data/keep", b"keep")?;
        symlink("data", "alias")?;
        for invalid in ["data/keep/", "data/keep/.", "data/keep/../keep", "alias/"] {
            assert_eq!(
                dua_trash::trash(invalid).unwrap_err().kind(),
                io::ErrorKind::NotADirectory,
                "{invalid}"
            );
        }
        assert!(dua_trash::trash("data").is_err());
        assert_eq!(fs::read("data/keep")?, b"keep");
        assert_eq!(fs::read_link("alias")?, Path::new("data"));
        let info = root.join("data/Trash/info");
        if info.try_exists()? {
            assert!(fs::read_dir(info)?.next().is_none());
        }
        Ok(())
    })
}

#[test]
fn handles_a_max_length_name() -> io::Result<()> {
    with_fixture("handles_a_max_length_name", None, |root| {
        let max_name = rustix::fs::statvfs(root)?.f_namemax;
        let name = "a".repeat(usize::try_from(max_name).unwrap());
        fs::write(&name, b"contents")?;
        let item = dua_trash::trash(&name)?;
        assert_eq!(item.original_path, root.join(&name));
        assert_eq!(fs::read(&item.trashed_path)?, b"contents");
        let info = fs::read_to_string(info_path(&item))?;
        assert!(info.lines().nth(1).unwrap().ends_with(&format!("/{name}")));
        Ok(())
    })
}

#[test]
fn falls_back_to_home() -> io::Result<()> {
    with_fixture(
        "falls_back_to_home",
        Some(Path::new("relative-data")),
        |root| {
            fs::write("original", b"contents")?;
            let item = dua_trash::trash("original")?;
            assert_eq!(item.original_path, root.join("original"));
            assert_eq!(
                item.trashed_path.parent(),
                Some(root.join("home/.local/share/Trash/files").as_path())
            );
            assert_eq!(fs::read(&item.trashed_path)?, b"contents");
            Ok(())
        },
    )
}

fn with_fixture(
    test: &str,
    xdg_data_home: Option<&Path>,
    run: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    const FIXTURE: &str = "DUA_TRASH_TEST_FIXTURE";
    if let Some(root) = env::var_os(FIXTURE) {
        return run(Path::new(&root));
    }

    // Child test processes keep both trash and environment changes isolated.
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().canonicalize()?;
    let home = root.join("home");
    fs::create_dir(&home)?;
    let output = Command::new(env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .current_dir(&root)
        .env(FIXTURE, &root)
        .env("XDG_DATA_HOME", xdg_data_home.unwrap_or(&root.join("data")))
        .env("HOME", home)
        .env("TZ", "UTC-09")
        .output()?;
    assert!(
        output.status.success(),
        "{test} failed in its fixture\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

fn info_path(item: &dua_trash::TrashedItem) -> PathBuf {
    let mut name = item.trashed_path.file_name().unwrap().to_owned();
    name.push(".trashinfo");
    item.trashed_path
        .parent()
        .unwrap()
        .with_file_name("info")
        .join(name)
}
