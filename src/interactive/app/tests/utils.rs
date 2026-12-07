use anyhow::{Context, Error, Result};
use crossbeam::channel::Receiver;
use crossterm::event::{Event, KeyCode};
use dua::{
    ByteFormat, Config, WalkOptions,
    traverse::{Entry, EntryData, Tree, TreeIndex},
};
use itertools::Itertools;
use std::{
    collections::BTreeSet,
    env::temp_dir,
    ffi::OsStr,
    fs::{copy, create_dir_all, remove_dir, remove_file},
    io::ErrorKind,
    path::{Path, PathBuf},
};
use tui::{Terminal, backend::TestBackend};

use crate::interactive::{app::tests::FIXTURE_PATH, terminal::TerminalApp, widgets::Language};

pub fn into_events<'a>(events: impl IntoIterator<Item = Event> + 'a) -> Receiver<Event> {
    let (key_send, key_receive) = crossbeam::channel::unbounded();
    for event in events {
        key_send
            .send(event)
            .expect("event is stored in the channel for later retrieval");
    }
    key_receive
}

pub fn into_keys<'a>(codes: impl IntoIterator<Item = KeyCode> + 'a) -> Receiver<Event> {
    into_events(codes.into_iter().map(|code| Event::Key(code.into())))
}

pub fn into_codes(input: &str) -> Receiver<Event> {
    into_keys(input.chars().map(KeyCode::Char))
}

pub fn node_by_index(app: &TerminalApp, id: TreeIndex) -> Entry<'_> {
    app.traversal.tree.entry(id).unwrap()
}

pub fn node_by_name(app: &TerminalApp, name: impl AsRef<OsStr>) -> Entry<'_> {
    node_by_index(app, index_by_name(app, name))
}

pub fn index_by_name_and_size(
    app: &TerminalApp,
    name: impl AsRef<OsStr>,
    size: Option<u128>,
) -> TreeIndex {
    let name = name.as_ref();
    let t: Vec<_> = app
        .traversal
        .tree
        .indices()
        .map(|idx| (idx, node_by_index(app, idx)))
        .filter_map(|(idx, e)| {
            if e.name == name && size.is_none_or(|s| s == e.size) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();
    match t.len() {
        1 => t[0],
        0 => panic!("Node named '{}' not found in tree", name.to_string_lossy()),
        n => panic!("Node named '{}' found {} times", name.to_string_lossy(), n),
    }
}

pub fn index_by_name(app: &TerminalApp, name: impl AsRef<OsStr>) -> TreeIndex {
    index_by_name_and_size(app, name, None)
}

pub struct WritableFixture {
    pub root: PathBuf,
}

impl Drop for WritableFixture {
    fn drop(&mut self) {
        delete_recursive(&self.root).ok();
    }
}

fn delete_recursive(path: impl AsRef<Path>) -> Result<()> {
    let mut files: Vec<_> = Vec::new();
    let mut dirs: Vec<_> = Vec::new();

    for entry in dua_core::walk(
        path.as_ref(),
        1,
        dua_core::Order::Completion,
        dua_core::Options::default(),
        |_| true,
    ) {
        let entry = entry?;
        let p = entry.path();
        if entry.file_type.is_dir() {
            dirs.push(p);
        } else {
            files.push(p);
        }
    }

    files
        .iter()
        .map(|f| remove_file(f).map_err(Error::from))
        .chain(
            dirs.iter()
                .sorted_by_key(|p| p.components().count())
                .rev()
                .map(|d| {
                    remove_dir(d).with_context(|| format!("Could not delete '{}'", d.display()))
                }),
        )
        .collect::<Result<_, _>>()
}

fn copy_recursive(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Result<(), Error> {
    for entry in dua_core::walk(
        src.as_ref(),
        1,
        dua_core::Order::ParentFirst,
        dua_core::Options::default(),
        |_| true,
    ) {
        let entry = entry?;
        let entry_path = entry.path();
        entry_path
            .strip_prefix(&src)
            .map_err(Error::from)
            .and_then(|relative_entry_path| {
                let dst = dst.as_ref().join(relative_entry_path);
                if entry.file_type.is_dir() {
                    create_dir_all(dst).map_err(Into::into)
                } else {
                    copy(&entry_path, dst)
                        .map(|_| ())
                        .or_else(|e| match e.kind() {
                            ErrorKind::AlreadyExists => Ok(()),
                            _ => Err(e),
                        })
                        .map_err(Into::into)
                }
            })?;
    }
    Ok(())
}

impl From<&'static str> for WritableFixture {
    fn from(fixture_name: &str) -> Self {
        const TEMP_TLD_DIRNAME: &str = "dua-unit";

        let src = fixture(fixture_name);
        let dst = temp_dir().join(TEMP_TLD_DIRNAME);
        create_dir_all(&dst).unwrap();

        let dst = dst.join(fixture_name);
        copy_recursive(src, &dst).unwrap();
        WritableFixture { root: dst }
    }
}

impl AsRef<Path> for WritableFixture {
    fn as_ref(&self) -> &Path {
        &self.root
    }
}

pub fn fixture(p: impl AsRef<Path>) -> PathBuf {
    Path::new(FIXTURE_PATH).join(p)
}

pub fn fixture_str(p: impl AsRef<Path>) -> String {
    fixture(p).to_str().unwrap().to_owned()
}

pub fn initialized_app_and_terminal_with_closure(
    fixture_paths: &[impl AsRef<Path>],
    convert: impl FnMut(&Path) -> PathBuf,
) -> Result<(Terminal<TestBackend>, TerminalApp), Error> {
    let (mut terminal, mut app) =
        untraversed_app_and_terminal_with_closure(fixture_paths, convert)?;
    let (_key_send, key_receive) = crossbeam::channel::bounded(0);
    app.traverse()?;
    app.run_until_traversed(&mut terminal, key_receive)?;

    Ok((terminal, app))
}

pub fn untraversed_app_and_terminal_with_closure(
    fixture_paths: &[impl AsRef<Path>],
    mut convert: impl FnMut(&Path) -> PathBuf,
) -> Result<(Terminal<TestBackend>, TerminalApp), Error> {
    let mut terminal = new_test_terminal()?;
    std::env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")))?;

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

    let input_paths = fixture_paths.iter().map(|c| convert(c.as_ref())).collect();

    let mut app = TerminalApp::initialize(
        &mut terminal,
        walk_options,
        ByteFormat::Metric,
        false, /* entry-check */
        input_paths,
        false,
        Config::default(),
        dua::traverse::Traversal::new(),
        None,
    )?;
    app.state.language = Language::English;

    Ok((terminal, app))
}

pub fn new_test_terminal() -> Result<Terminal<TestBackend>, std::convert::Infallible> {
    Terminal::new(TestBackend::new(40, 20))
}

pub fn initialized_app_and_terminal_from_paths(
    fixture_paths: &[PathBuf],
) -> Result<(Terminal<TestBackend>, TerminalApp), Error> {
    fn to_path_buf(p: &Path) -> PathBuf {
        p.to_path_buf()
    }
    initialized_app_and_terminal_with_closure(fixture_paths, to_path_buf)
}

pub fn initialized_app_and_terminal_from_fixture(
    fixture_paths: &[&str],
) -> Result<(Terminal<TestBackend>, TerminalApp), Error> {
    initialized_app_and_terminal_with_closure(fixture_paths, |p| fixture(p))
}

pub fn untraversed_app_and_terminal_from_fixture(
    fixture_paths: &[&str],
) -> Result<(Terminal<TestBackend>, TerminalApp), Error> {
    untraversed_app_and_terminal_with_closure(fixture_paths, |p| fixture(p))
}

pub fn sample_01_tree() -> Tree {
    let mut tree = Tree::new();
    {
        let mut add_node = make_add_node(&mut tree);
        #[cfg(not(windows))]
        let root_size = 1_275_454;
        #[cfg(windows)]
        let root_size = 1259069;
        let rn = add_node("", root_size, 14, None);
        {
            let sn = add_node(&fixture_str("sample-01"), root_size, 14, Some(rn));
            {
                add_node(".hidden.666", 666, 0, Some(sn));
                add_node("a", 256, 0, Some(sn));
                add_node("b.empty", 0, 0, Some(sn));
                #[cfg(not(windows))]
                add_node("c.lnk", 1, 0, Some(sn));
                #[cfg(windows)]
                add_node("c.lnk", 0, 0, Some(sn));

                #[cfg(not(windows))]
                let dn = add_node("dir", 1_270_312, 8, Some(sn));
                #[cfg(windows)]
                let dn = add_node("dir", 1258024, 8, Some(sn));
                {
                    add_node("1000bytes", 1000, 0, Some(dn));
                    add_node("dir-a.1mb", 1_000_000, 0, Some(dn));
                    add_node("dir-a.kb", 1024, 0, Some(dn));
                    #[cfg(not(windows))]
                    let en = add_node("empty-dir", 4096, 2, Some(dn));
                    #[cfg(windows)]
                    let en = add_node("empty-dir", 0, 2, Some(dn));
                    {
                        add_node(".gitkeep", 0, 0, Some(en));
                    }
                    #[cfg(not(windows))]
                    let sub = add_node("sub", 260_096, 2, Some(dn));
                    #[cfg(windows)]
                    let sub = add_node("sub", 256_000, 2, Some(dn));
                    {
                        add_node("dir-sub-a.256kb", 256_000, 0, Some(sub));
                    }
                }
                add_node("z123.b", 123, 0, Some(sn));
            }
        }
    }
    tree
}

pub fn sample_02_tree(use_native_separator: bool) -> (Tree, TreeIndex) {
    let mut tree = Tree::new();
    let root_index: TreeIndex;
    {
        let mut add_node = make_add_node(&mut tree);
        #[cfg(not(windows))]
        let root_size = 17924;
        #[cfg(windows)]
        let root_size = 1540;
        root_index = add_node("", root_size, 10, None);
        {
            let sn = add_node(
                format!(
                    "{FIXTURE_PATH}{}sample-02",
                    if use_native_separator {
                        std::path::MAIN_SEPARATOR_STR
                    } else {
                        "/"
                    }
                )
                .as_str(),
                root_size,
                10,
                Some(root_index),
            );
            {
                add_node("a", 256, 0, Some(sn));
                add_node("b", 1, 0, Some(sn));
                #[cfg(not(windows))]
                let dn = add_node("dir", 13571, 7, Some(sn));
                #[cfg(windows)]
                let dn = add_node("dir", 1283, 7, Some(sn));
                {
                    add_node("c", 257, 0, Some(dn));
                    add_node("d", 2, 0, Some(dn));
                    #[cfg(not(windows))]
                    let en = add_node("empty-dir", 4096, 2, Some(dn));
                    #[cfg(windows)]
                    let en = add_node("empty-dir", 0, 2, Some(dn));
                    {
                        add_node(".gitkeep", 0, 0, Some(en));
                    }
                    #[cfg(not(windows))]
                    let sub = add_node("sub", 5120, 2, Some(dn));
                    #[cfg(windows)]
                    let sub = add_node("sub", 1024, 2, Some(dn));
                    {
                        add_node("e", 1024, 0, Some(sub));
                    }
                }
            }
        }
    }
    (tree, root_index)
}

pub fn make_add_node(
    t: &mut Tree,
) -> impl FnMut(&str, u128, u64, Option<TreeIndex>) -> TreeIndex + '_ {
    move |name, size, entry_count, maybe_from_idx| {
        let data = EntryData {
            size,
            entry_count: (entry_count > 0).then_some(entry_count),
            ..Default::default()
        };
        if let Some(parent) = maybe_from_idx {
            t.add_child(parent, name, data)
        } else {
            t.add_root(name, data)
        }
    }
}
