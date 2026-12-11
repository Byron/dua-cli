use crate::interactive::app::tests::utils::{
    WritableFixture, initialized_app_and_terminal_from_paths, into_codes, into_events,
    new_test_terminal,
};
use crate::interactive::terminal::TerminalApp;
use crate::interactive::widgets::Language;
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use dua::{ByteFormat, Config, WalkOptions};
use pretty_assertions::assert_eq;
use std::{collections::BTreeSet, fs};
use tempfile::TempDir;

fn marked_file_names(app: &TerminalApp, message: &str) -> BTreeSet<String> {
    app.window
        .mark
        .as_ref()
        .expect(message)
        .marked()
        .values()
        .map(|entry| {
            entry
                .path
                .file_name()
                .expect("marked path has a final component")
                .to_string_lossy()
                .to_string()
        })
        .collect()
}

#[test]
fn single_directory_anchors_refresh_title_and_gitignore() -> Result<()> {
    for initial_name in [None, Some("existing.ignored")] {
        let fixture = TempDir::new()?;
        let repo = fixture.path().canonicalize()?;
        gix::init(&repo)?;
        fs::write(repo.join(".gitignore"), b"*.ignored\n")?;
        let root = repo.join("expanded");
        fs::create_dir(&root)?;
        let ignored = root.join("ignored-dir");
        fs::create_dir(&ignored)?;
        fs::write(ignored.join("contents"), b"ignored")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&ignored, root.join("link"))?;
        let mut expected_paths = BTreeSet::new();
        if let Some(name) = initial_name {
            let path = root.join(name);
            fs::write(&path, b"existing")?;
            expected_paths.insert(path);
        }
        let mut terminal = new_test_terminal()?;
        let mut app = TerminalApp::initialize(
            &mut terminal,
            WalkOptions {
                base_dir: Some(root.clone()),
                ignore_dirs: dua::canonicalize_ignore_dirs(&[ignored]),
                ..crate::snapshot_walk_options()
            },
            ByteFormat::Metric,
            true,
            vec![root.clone()],
            true,
            Config::default(),
            dua::traverse::Traversal::new(),
            None,
        )?;

        let tree = app.state.tree_view(&mut app.traversal);
        assert_eq!(
            app.state.display_path(&tree),
            root,
            "initial_name={initial_name:?}: the initial title shows the directory before traversal"
        );
        let snapshot_path = repo.join("scan.dua");
        app.traverse_and_export(snapshot_path.clone(), None)?;
        app.process_events_once(&mut terminal, into_events([]))?;
        assert_eq!(
            app.state.entries.len(),
            expected_paths.len(),
            "initial_name={initial_name:?}: the scan opens inside the directory"
        );
        let snapshot = dua::snapshot::read(fs::File::open(snapshot_path)?)?;
        assert_eq!(snapshot.roots.len(), 1);
        assert_eq!(
            snapshot.traversal.tree.children(snapshot.roots[0]).count(),
            expected_paths.len(),
            "the snapshot omits the same entries as the initial view"
        );
        assert_eq!(
            app.state
                .gitignored_entries
                .as_ref()
                .map(|entries| entries.len()),
            Some(expected_paths.len()),
            "initial_name={initial_name:?}: gitignore detection must be enabled and match all initial entries using the parent repository's .gitignore"
        );

        let added = root.join("new.ignored");
        fs::write(&added, b"new")?;
        expected_paths.insert(added);
        app.process_events_once(&mut terminal, into_codes("u"))?;
        assert_eq!(app.state.entries.len(), 1);
        assert_eq!(app.state.entries[0].name, root);
        let root_index = app.state.entries[0].index;
        assert_eq!(app.state.navigation.selected, Some(root_index));
        app.process_events_once(&mut terminal, into_codes("x"))?;
        let pane = app.window.mark.as_ref().expect("root is marked");
        assert!(pane.marked().contains_key(&root_index));

        app.process_events_once(&mut terminal, into_codes("R"))?;
        assert_eq!(app.state.entries.len(), 1);
        assert_eq!(app.state.entries[0].name, root);
        app.process_events_once(&mut terminal, into_codes("oR"))?;

        let tree = app.state.tree_view(&mut app.traversal);
        assert_eq!(
            app.state.display_path(&tree),
            root,
            "initial_name={initial_name:?}: refresh keeps the title anchored to the directory"
        );
        assert_eq!(
            app.state
                .entries
                .iter()
                .map(|entry| tree.path_of(entry.index))
                .collect::<BTreeSet<_>>(),
            expected_paths,
            "initial_name={initial_name:?}: refresh preserves existing entries and discovers the new file"
        );
        assert_eq!(
            app.state
                .gitignored_entries
                .as_ref()
                .map(|entries| entries.len()),
            Some(expected_paths.len()),
            "initial_name={initial_name:?}: gitignore detection must remain enabled and match all refreshed entries using the parent repository's .gitignore"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn interactive_scan_keeps_long_descendants() -> Result<()> {
    const SNAPSHOT_ENV: &str = "DUA_TEST_LONG_PATH_SNAPSHOT";
    const TEST: &str =
        "interactive::app::tests::journeys_with_writes::interactive_scan_keeps_long_descendants";

    if let Some(snapshot) = std::env::var_os(SNAPSHOT_ENV) {
        let snapshot = std::path::PathBuf::from(snapshot);
        let mut options = crate::snapshot_walk_options();
        options.ignore_patterns =
            dua::IgnorePatterns::from_files(&[snapshot.with_extension("ignore")])?;
        let (inputs, open_root) = crate::interactive_input_paths(Vec::new(), &mut options)?;
        let mut terminal = new_test_terminal()?;
        let mut app = TerminalApp::initialize(
            &mut terminal,
            options,
            ByteFormat::Bytes,
            true,
            inputs,
            open_root,
            Config::default(),
            dua::traverse::Traversal::new(),
            None,
        )?;
        app.traverse_and_export(snapshot.clone(), None)?;
        assert_eq!(
            app.process_events_once(&mut terminal, into_events([]))?
                .num_errors,
            0
        );
        assert_eq!(app.state.entries.len(), 1);
        assert!(app.state.entries[0].exists && app.state.entries[0].is_dir);
        let snapshot = dua::snapshot::read(fs::File::open(snapshot)?)?;
        assert_eq!(snapshot.roots.len(), 1);
        assert_eq!(
            snapshot.traversal.tree.path_of(snapshot.roots[0]),
            std::env::current_dir()?
        );

        assert_eq!(
            app.process_events_once(&mut terminal, into_codes("oR"))?
                .num_errors,
            0
        );
        assert_eq!(app.state.entries.len(), 1);
        assert_eq!(app.state.entries[0].name.as_os_str(), "payload");
        assert!(app.state.entries[0].exists);

        app.process_events_once(&mut terminal, into_codes("x"))?;
        let tree = app.state.tree_view(&mut app.traversal);
        app.state.start_deletion(
            &app.window,
            &tree,
            app.display,
            crate::interactive::widgets::MarkMode::Delete,
        )?;
        app.process_events_once(&mut terminal, into_events([]))?;
        assert!(app.state.entries.is_empty());
        return Ok(());
    }

    let fixture = TempDir::new()?;
    let fixture_path = fixture.path().canonicalize()?;
    let source = fixture_path.join("source");
    let child = source.join("d".repeat(150));
    fs::create_dir_all(&child)?;
    fs::write(child.join("payload"), b"keep")?;
    fs::write(source.join("hidden"), b"omit")?;
    let mut parent = fixture_path.clone();
    while parent.as_os_str().len() < 880 {
        parent.push("p".repeat((879 - parent.as_os_str().len()).clamp(1, 140)));
        fs::create_dir(&parent)?;
    }
    let directory = parent.join("start");
    fs::rename(source, &directory)?;
    let snapshot = fixture_path.join("long.dua");
    fs::write(snapshot.with_extension("ignore"), b"/hidden\n")?;
    let child_result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", TEST, "--nocapture"])
        .current_dir(directory)
        .env(SNAPSHOT_ENV, &snapshot)
        .output()?;
    assert!(
        child_result.status.success() && snapshot.is_file(),
        "{}\n{}",
        String::from_utf8_lossy(&child_result.stdout),
        String::from_utf8_lossy(&child_result.stderr)
    );
    Ok(())
}

#[test]
fn refresh_discards_marks_before_reusing_tree_indices() -> Result<()> {
    let fixture = TempDir::new()?;
    let root = fixture.path().canonicalize()?;
    let removed = root.join("old");
    fs::create_dir(&removed)?;
    fs::write(removed.join("data"), b"old")?;
    let (mut terminal, mut app) =
        initialized_app_and_terminal_from_paths(std::slice::from_ref(&root))?;
    app.process_events_once(&mut terminal, into_codes("ox"))?;
    assert!(app.window.mark.is_some());

    fs::remove_dir_all(removed)?;
    let replacement = root.join("precious");
    fs::create_dir(&replacement)?;
    fs::write(replacement.join("data"), b"keep")?;
    app.process_events_once(&mut terminal, into_codes("R"))?;
    assert!(
        app.window.mark.is_none(),
        "stale marks must not follow recycled indices"
    );
    app.process_events_once(
        &mut terminal,
        into_events([
            Event::Key(KeyCode::Tab.into()),
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        ]),
    )?;
    assert_eq!(fs::read(replacement.join("data"))?, b"keep");
    Ok(())
}

#[test]
fn deletion_is_queued_and_runs_automatically_after_the_scan() -> Result<()> {
    use crate::interactive::app::{state::FilesystemScan, tree_view::TreeView};
    use dua::traverse::BackgroundTraversal;

    let dir = TempDir::new()?;
    let root = dir.path().join("to-delete");
    fs::create_dir(&root)?;
    fs::write(root.join("file"), b"keep until the scan finishes")?;
    let (mut terminal, mut app) =
        initialized_app_and_terminal_from_paths(std::slice::from_ref(&root))?;
    app.process_events(
        &mut terminal,
        into_events([
            Event::Key(KeyCode::Char('d').into()),
            Event::Key(KeyCode::Tab.into()),
        ]),
    )?;
    let marked = marked_file_names(&app, "directory is marked");
    let node_count = app.traversal.tree.len();

    // Keep a scan active until its Finished event is processed.
    app.state.scan = Some(FilesystemScan {
        active_traversal: BackgroundTraversal::start(
            app.traversal.root_index,
            &app.state.walk_options,
            Vec::new(),
            None,
            false,
            false,
        )?,
        previous_selection: None,
        previous_cleanup_view: None,
        snapshot_export: None,
    });
    let delete_key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
    for key in [
        delete_key,
        KeyCode::Char('x').into(),
        #[cfg(feature = "trash-move")]
        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
    ] {
        app.state.dispatch_to_mark_pane(
            key,
            &mut app.window,
            &mut TreeView {
                traversal: &mut app.traversal,
                scope: None,
                glob_tree_root: None,
                glob_matches: None,
            },
            app.display,
            &app.config,
        );
        assert_eq!(
            app.state.message.as_deref(),
            Some("Deletion queued; waiting for the scan to finish")
        );
        assert!(
            app.state.deletion.is_none(),
            "no worker starts during the scan"
        );
        assert!(matches!(
            app.state.queued_deletion,
            Some(crate::interactive::widgets::MarkMode::Delete)
        ));
        assert!(root.join("file").exists());
        assert_eq!(app.traversal.tree.len(), node_count);
        assert_eq!(
            marked_file_names(&app, "queued marks cannot be changed"),
            marked
        );
        assert!(app.state.scan.is_some());
    }

    let result = app.process_events_once(&mut terminal, into_events([]))?;
    assert_eq!(result.num_errors, 0);
    assert!(
        !root.exists(),
        "the queued deletion runs without another confirmation"
    );
    assert!(app.state.scan.is_none());
    assert!(!app.state.is_deleting());
    assert!(app.window.mark.is_none());
    assert_eq!(app.traversal.tree.len(), 1);
    Ok(())
}

#[test]
#[cfg(not(target_os = "windows"))] // it stopped working here, don't know if it's truly broken or if it's the test. Let's wait for windows users to report.
fn basic_user_journey_with_deletion() -> Result<()> {
    use crate::interactive::app::tests::utils::into_events;

    let fixture = WritableFixture::from("sample-02");
    let (mut terminal, mut app) =
        initialized_app_and_terminal_from_paths(std::slice::from_ref(&fixture.root))?;

    // With a selection of items
    app.process_events(&mut terminal, into_codes("doddd"))?;

    assert_eq!(
        app.window.mark.as_ref().map(|p| p.marked().len()),
        Some(4),
        "expecting 4 selected items, the parent dir, and some children"
    );

    assert!(fixture.as_ref().is_dir(), "expecting fixture root to exist");

    // When selecting the marker window and pressing the combination to delete entries
    app.process_events(
        &mut terminal,
        into_events([
            Event::Key(KeyCode::Tab.into()),
            Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)),
        ]),
    )?;
    assert!(
        app.window.mark.is_none(),
        "the marker pane is gone as all items have been removed"
    );
    assert_eq!(
        app.state.navigation().selected,
        None,
        "nothing is left to be selected"
    );
    assert_eq!(
        app.state.navigation().view_root,
        app.traversal.root_index,
        "the only root left is the top-level"
    );
    assert!(
        !fixture.as_ref().is_dir(),
        "the directory should have been deleted",
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn gitignored_entries_are_marked_with_dedicated_key() -> Result<()> {
    let fixture = TempDir::new()?;
    let root = fixture.path();
    fs::write(root.join("Cargo.toml"), [])?;
    fs::create_dir_all(root.join(".git/objects"))?;
    fs::create_dir_all(root.join(".git/refs/heads"))?;
    fs::write(root.join(".git/HEAD"), b"ref: refs/heads/main\n")?;
    fs::write(
        root.join(".git/config"),
        b"[core]
	repositoryformatversion = 0
	filemode = true
	bare = false
",
    )?;
    fs::write(
        root.join(".gitignore"),
        b"ignored.log
ignored_dir/
ignored-link
target/
remove.tmp
$precious.tmp
!keep.tmp
",
    )?;
    fs::write(root.join("ignored.log"), [])?;
    fs::create_dir_all(root.join("ignored_dir"))?;
    fs::write(root.join("ignored_dir/file"), [])?;
    fs::write(root.join("remove.tmp"), [])?;
    fs::write(root.join("precious.tmp"), [])?;
    fs::write(root.join("keep.tmp"), [])?;
    std::os::unix::fs::symlink(root.join("keep.tmp"), root.join("ignored-link"))?;
    fs::create_dir_all(root.join("target/debug"))?;
    fs::write(root.join("target/debug/app"), [])?;
    fs::write(root.join("target/output.bin"), [])?;

    let mut terminal = new_test_terminal()?;
    let walk_options = WalkOptions {
        threads: 1,
        apparent_size: true,
        count_hard_links: false,
        cross_filesystems: false,
        ignore_dirs: BTreeSet::default(),
        ignore_patterns: None,
        metadata_options: dua::TraversalOptions::default(),
        base_dir: None,
    };
    let (_key_send, key_receive) = crossbeam::channel::bounded(0);
    let mut app = TerminalApp::initialize(
        &mut terminal,
        walk_options,
        ByteFormat::Metric,
        true,
        vec![root.to_owned()],
        false,
        Config::default(),
        dua::traverse::Traversal::new(),
        None,
    )?;
    app.state.language = Language::English;
    app.traverse()?;
    app.run_until_traversed(&mut terminal, key_receive)?;

    app.process_events(&mut terminal, into_codes("o"))?;

    let gitignored_names = app
        .state
        .entries
        .iter()
        .filter(|entry| {
            app.state
                .gitignored_entries
                .as_ref()
                .is_some_and(|entries| entries.contains(&entry.index))
        })
        .map(|entry| entry.name.to_string_lossy().to_string())
        .collect::<BTreeSet<_>>();

    assert_eq!(
        gitignored_names,
        BTreeSet::from([
            "ignored.log".to_string(),
            "ignored_dir".to_string(),
            "ignored-link".to_string(),
            // "precious.tmp".to_string(), # precious file is notably absent from highlighted files
            "remove.tmp".to_string(),
            "target".to_string(),
        ])
    );
    assert_eq!(
        app.state
            .cleanup_candidates
            .as_ref()
            .map_or(0, BTreeSet::len),
        1,
        "built-in cleanup candidates stay separate"
    );
    assert_eq!(
        app.state.message.as_deref(),
        Some("1 cleanup, 5 gitignored"),
        "footer message describes both annotation types"
    );
    app.process_events(&mut terminal, into_codes("i"))?;
    assert!(
        app.state.gitignored_entries.is_none(),
        "gitignored entry detection can be disabled"
    );
    assert_eq!(
        app.state.message.as_deref(),
        Some("1 cleanup candidate"),
        "footer message drops gitignore details when disabled"
    );
    app.process_events(&mut terminal, into_codes("i"))?;
    assert_eq!(
        app.state.message.as_deref(),
        Some("1 cleanup, 5 gitignored"),
        "gitignored entry detection can be enabled again"
    );

    let target_index = app
        .state
        .entries
        .iter()
        .find(|entry| entry.name == std::path::Path::new("target"))
        .expect("target directory is visible")
        .index;
    app.state.navigation_mut().select(Some(target_index));
    app.process_events(&mut terminal, into_codes("o"))?;

    let target_gitignored_names = app
        .state
        .entries
        .iter()
        .filter(|entry| {
            app.state
                .gitignored_entries
                .as_ref()
                .is_some_and(|entries| entries.contains(&entry.index))
        })
        .map(|entry| entry.name.to_string_lossy().to_string())
        .collect::<BTreeSet<_>>();

    assert_eq!(
        target_gitignored_names,
        BTreeSet::from(["debug".to_string(), "output.bin".to_string()]),
        "entries inside an ignored directory are ignored as well as we use repository discovery"
    );

    app.process_events(&mut terminal, into_codes("u"))?;
    app.process_events(&mut terminal, into_codes("I"))?;

    assert_eq!(
        marked_file_names(&app, "gitignored entries are marked"),
        BTreeSet::from([
            "ignored.log".to_string(),
            "ignored_dir".to_string(),
            "ignored-link".to_string(),
            "remove.tmp".to_string(),
            "target".to_string(),
        ])
    );

    Ok(())
}

#[test]
#[cfg(not(target_os = "windows"))]
fn cleanup_candidates_are_marked_with_one_key_after_entering_project_dir() -> Result<()> {
    let fixture = TempDir::new()?;
    let root = fixture.path();
    fs::write(root.join("Cargo.toml"), [])?;
    fs::write(root.join("package.json"), [])?;
    fs::create_dir_all(root.join("target/debug"))?;
    fs::write(root.join("target/debug/app"), [])?;
    fs::create_dir_all(root.join("node_modules/package"))?;
    fs::write(root.join("node_modules/package/index.js"), [])?;
    fs::create_dir_all(root.join("__pycache__"))?;
    fs::write(root.join("__pycache__/module.pyc"), [])?;
    fs::create_dir_all(root.join("build"))?;
    fs::write(root.join("build/release-artifact"), [])?;

    let mut terminal = new_test_terminal()?;
    let walk_options = WalkOptions {
        threads: 1,
        apparent_size: true,
        count_hard_links: false,
        cross_filesystems: false,
        ignore_dirs: BTreeSet::default(),
        ignore_patterns: None,
        metadata_options: dua::TraversalOptions::default(),
        base_dir: None,
    };
    let (_key_send, key_receive) = crossbeam::channel::bounded(0);
    let mut app = TerminalApp::initialize(
        &mut terminal,
        walk_options,
        ByteFormat::Metric,
        true,
        vec![root.to_owned()],
        false,
        Config::default(),
        dua::traverse::Traversal::new(),
        None,
    )?;
    app.state.language = Language::English;
    app.traverse()?;
    app.run_until_traversed(&mut terminal, key_receive)?;

    app.process_events(&mut terminal, into_codes("o"))?;

    assert_eq!(
        app.state
            .cleanup_candidates
            .as_ref()
            .map_or(0, BTreeSet::len),
        3
    );
    app.process_events(&mut terminal, into_codes("t"))?;
    assert!(
        app.state.cleanup_candidates.is_none(),
        "cleanup candidate detection can be disabled"
    );
    app.process_events(&mut terminal, into_codes("t"))?;
    assert_eq!(
        app.state
            .cleanup_candidates
            .as_ref()
            .map_or(0, BTreeSet::len),
        3,
        "cleanup candidate detection can be enabled again"
    );

    app.process_events(
        &mut terminal,
        into_events([
            Event::Key(KeyCode::Char('/').into()),
            Event::Key(KeyCode::Char('t').into()),
            Event::Key(KeyCode::Char('a').into()),
            Event::Key(KeyCode::Char('r').into()),
            Event::Key(KeyCode::Char('g').into()),
            Event::Key(KeyCode::Char('e').into()),
            Event::Key(KeyCode::Char('t').into()),
            Event::Key(KeyCode::Enter.into()),
        ]),
    )?;
    assert!(
        app.state
            .cleanup_candidates
            .as_ref()
            .is_some_and(BTreeSet::is_empty),
        "glob views should not offer cleanup candidates"
    );

    app.process_events(
        &mut terminal,
        into_events([Event::Key(KeyCode::Char('q').into())]),
    )?;
    assert_eq!(
        app.state
            .cleanup_candidates
            .as_ref()
            .map_or(0, BTreeSet::len),
        3
    );

    app.process_events(&mut terminal, into_codes("X"))?;
    app.process_events(
        &mut terminal,
        into_events([
            Event::Key(KeyCode::Tab.into()),
            Event::Key(KeyCode::Char('a').into()),
        ]),
    )?;
    app.process_events(&mut terminal, into_codes("X"))?;

    assert_eq!(
        marked_file_names(&app, "cleanup candidates are marked"),
        BTreeSet::from([
            "__pycache__".to_string(),
            "node_modules".to_string(),
            "target".to_string(),
        ])
    );
    Ok(())
}

#[test]
#[cfg(not(target_os = "windows"))]
fn cleanup_marking_skips_directories_without_project_markers() -> Result<()> {
    let fixture = TempDir::new()?;
    let root = fixture.path();
    fs::create_dir_all(root.join("target/debug"))?;
    fs::write(root.join("target/debug/app"), [])?;
    fs::create_dir_all(root.join("node_modules/package"))?;
    fs::write(root.join("node_modules/package/index.js"), [])?;
    fs::create_dir_all(root.join("__pycache__"))?;
    fs::write(root.join("__pycache__/module.pyc"), [])?;
    fs::create_dir_all(root.join("build"))?;
    fs::write(root.join("build/release-artifact"), [])?;

    fs::create_dir(root.join(".venv"))?;
    fs::create_dir(root.join("Cargo.toml"))?; // A directory is not a manifest.

    let mut terminal = new_test_terminal()?;
    let walk_options = WalkOptions {
        threads: 1,
        apparent_size: true,
        count_hard_links: false,
        cross_filesystems: false,
        ignore_dirs: BTreeSet::default(),
        ignore_patterns: None,
        metadata_options: dua::TraversalOptions::default(),
        base_dir: None,
    };
    let (_key_send, key_receive) = crossbeam::channel::bounded(0);
    let mut app = TerminalApp::initialize(
        &mut terminal,
        walk_options,
        ByteFormat::Metric,
        true,
        vec![root.to_owned()],
        false,
        Config::default(),
        dua::traverse::Traversal::new(),
        None,
    )?;
    app.state.language = Language::English;
    app.traverse()?;
    app.run_until_traversed(&mut terminal, key_receive)?;

    app.process_events(&mut terminal, into_codes("o"))?;

    app.process_events(&mut terminal, into_codes("X"))?;

    assert_eq!(
        marked_file_names(&app, "only the generated Python cache is marked"),
        BTreeSet::from(["__pycache__".to_string()])
    );
    Ok(())
}
