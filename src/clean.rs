use std::{
    collections::{BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod git;

/// Conservatively protect Git markers in every ASCII case, including on case-sensitive disks.
pub(crate) fn is_git_dir_name(name: &OsStr) -> bool {
    name.as_encoded_bytes().eq_ignore_ascii_case(b".git")
}

/// Return whether a directory name is a known cleanup candidate.
#[must_use]
pub fn is_cleanup_dir_name(name: &OsStr) -> bool {
    [
        ".mypy_cache",
        ".pytest_cache",
        ".ruff_cache",
        ".tox",
        ".venv",
        ".zig-cache",
        "__pycache__",
        "node_modules",
        "target",
        "venv",
        "zig-cache",
        "zig-out",
    ]
    .binary_search_by(|candidate| OsStr::new(candidate).cmp(name))
    .is_ok()
}

/// Return the acceptable manifests for a candidate that requires one beside it.
fn required_parent_manifests(name: &OsStr) -> Option<&'static [&'static str]> {
    if name == "target" {
        Some(&["Cargo.toml"])
    } else if name == "node_modules" {
        Some(&["package.json", "pnpm-workspace.yaml"])
    } else {
        None
    }
}

/// Recognize `node_modules` even when a path uses different case on disk.
fn is_node_modules_name(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .eq_ignore_ascii_case(b"node_modules")
}

fn is_inside_node_modules(path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .filter_map(Path::file_name)
        .any(is_node_modules_name)
}

/// Check a real directory's name and filesystem markers, excluding Git metadata and installed packages.
/// This does not perform the separate Git index checks used by `dua clean`.
#[must_use]
pub fn has_cleanup_markers(path: &Path) -> bool {
    let raw_name = path.file_name().unwrap_or_default();
    if !is_cleanup_dir_name(raw_name)
        || !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    let name = path.file_name().unwrap_or_default();
    if name != raw_name
        || is_inside_node_modules(&path)
        || path
            .components()
            .any(|component| is_git_dir_name(component.as_os_str()))
    {
        return false;
    }

    let mut progress = Progress::default();
    if let Some(names) = required_parent_manifests(name) {
        path.parent()
            .is_some_and(|parent| has_regular_file(parent, names, &mut progress))
    } else if name == ".venv" || name == "venv" {
        has_regular_file(&path, &["pyvenv.cfg"], &mut progress)
    } else {
        true
    }
}

/// Project manifests found in a directory listing, so its children need no extra reads.
#[derive(Clone, Copy)]
struct Manifests {
    cargo: bool,
    package_json: bool,
    pnpm_workspace: bool,
}

impl Manifests {
    fn contains_any(self, manifests: &[&str]) -> bool {
        manifests.iter().any(|&manifest| match manifest {
            "Cargo.toml" => self.cargo,
            "package.json" => self.package_json,
            "pnpm-workspace.yaml" => self.pnpm_workspace,
            _ => false,
        })
    }
}

pub(crate) enum DiscoveryEvent {
    Candidate { path: PathBuf, search_root: PathBuf },
    Progress { entries: u64, io_errors: u64 },
}

pub(crate) fn discover(
    input: Vec<PathBuf>,
    walk_options: crate::WalkOptions,
    depth: Option<usize>,
    pattern_root: Option<PathBuf>,
    mut send: impl FnMut(DiscoveryEvent) -> bool,
) {
    let mut progress = Progress::default();
    if !progress.send(&mut send, true) {
        return;
    }
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            progress.error(Path::new("."), err);
            progress.send(&mut send, true);
            return;
        }
    };
    let input = if input.is_empty() {
        vec![cwd.clone()]
    } else {
        input
    };
    let pattern_root = pattern_root.map(|root| {
        root.canonicalize().unwrap_or_else(|_| {
            gix::path::normalize(root.as_path().into(), &cwd)
                .map_or_else(|| root.clone(), |path| path.into_owned())
        })
    });
    let mut roots = Vec::new();
    for path in input {
        progress.entries += 1;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => match path.canonicalize() {
                Ok(path) => roots.push(path),
                Err(err) => progress.error(&path, err),
            },
            Ok(_) => {}
            Err(err) => progress.error(&path, err),
        }
        if !progress.send(&mut send, false) {
            return;
        }
    }
    roots.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });
    roots.dedup();
    let mut searched = Vec::<PathBuf>::new();
    let mut candidates = BTreeSet::<PathBuf>::new();
    let mut git = git::Filter::default();
    // ponytail: one discovery reader; use directory workers if enumeration becomes the bottleneck.
    for root in roots {
        if root
            .components()
            .any(|component| is_git_dir_name(component.as_os_str()))
            || is_inside_node_modules(&root)
        {
            continue;
        }
        if depth.is_none() && searched.iter().any(|parent| root.starts_with(parent)) {
            continue;
        }
        searched.push(root.clone());
        let pattern_root = pattern_root.as_ref().unwrap_or(&root);
        let device = if walk_options.cross_filesystems {
            0
        } else {
            match crate::crossdev::init(&root) {
                Ok(device) => device,
                Err(err) => {
                    progress.error(&root, err);
                    continue;
                }
            }
        };
        // Finish an ancestor input before nested inputs, preserving each input's depth budget.
        let mut pending = VecDeque::from([(root.clone(), 0, None)]);
        while let Some((path, level, parent_manifests)) = pending.pop_front() {
            if !progress.send(&mut send, false) {
                return;
            }
            if path.file_name().is_some_and(is_git_dir_name)
                || path
                    .ancestors()
                    .any(|ancestor| candidates.contains(ancestor))
                || is_excluded(&path, pattern_root, &cwd, &walk_options)
            {
                continue;
            }
            if !walk_options.cross_filesystems {
                match crate::crossdev::init(&path) {
                    Ok(found) if found != device => continue,
                    Ok(_) => {}
                    Err(err) => {
                        progress.error(&path, err);
                        continue;
                    }
                }
            }
            let name = path.file_name().unwrap_or_default();
            let qualifies = is_cleanup_dir_name(name)
                && if let Some(names) = required_parent_manifests(name) {
                    parent_manifests.map_or_else(
                        || {
                            path.parent().is_some_and(|parent| {
                                has_regular_file(parent, names, &mut progress)
                            })
                        },
                        |manifests: Manifests| manifests.contains_any(names),
                    )
                } else if name == ".venv" || name == "venv" {
                    has_regular_file(&path, &["pyvenv.cfg"], &mut progress)
                } else {
                    true
                };
            if qualifies {
                match git.is_candidate(&path) {
                    Ok(true) => {
                        candidates.insert(path.clone());
                        if !send(DiscoveryEvent::Candidate {
                            path,
                            search_root: pattern_root.clone(),
                        }) {
                            return;
                        }
                        continue;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        progress.error(&path, err);
                        continue;
                    }
                }
            }
            // Installed packages can ship binaries in directories like `zig-out`.
            if is_node_modules_name(name) || depth.is_some_and(|limit| level >= limit) {
                continue;
            }
            let Some(entries) = read_directory(&path, &mut progress, &mut send) else {
                if progress.cancelled {
                    return;
                }
                continue;
            };
            // The complete batch identifies repository markers before processing any children.
            // Bare repository contents are administrative, whereas worktrees remain searchable.
            let has = |name: &str, directory: bool| {
                entries.iter().any(|(entry_name, kind)| {
                    entry_name == name
                        && if directory {
                            kind.is_dir()
                        } else {
                            kind.is_file()
                        }
                })
            };
            if has("HEAD", false) && has("objects", true) && has("refs", true) {
                continue;
            }
            let manifests = Manifests {
                cargo: has("Cargo.toml", false),
                package_json: has("package.json", false),
                pnpm_workspace: has("pnpm-workspace.yaml", false),
            };
            pending.extend(entries.into_iter().filter_map(|(name, kind)| {
                (kind.is_dir() && !is_git_dir_name(&name))
                    .then(|| (path.join(name), level + 1, Some(manifests)))
            }));
        }
    }
    progress.send(&mut send, true);
}

fn is_excluded(path: &Path, root: &Path, cwd: &Path, options: &crate::WalkOptions) -> bool {
    options
        .ignore_dirs
        .iter()
        .any(|ignored| path.starts_with(ignored))
        || options.ignore_patterns.as_ref().is_some_and(|patterns| {
            crate::pattern_relative_path(path, cwd, root)
                .is_some_and(|relative| patterns.is_excluded(relative, true))
        })
}

/// Search permission on the directory is enough to check named markers.
/// Slower on Windows (than a dirlist), but this is fine for now.
fn has_regular_file(path: &Path, names: &[&str], progress: &mut Progress) -> bool {
    names.iter().any(|name| {
        let marker = path.join(name);
        progress.entries += 1;
        match fs::symlink_metadata(&marker) {
            Ok(metadata) => metadata.is_file(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => {
                progress.error(&marker, err);
                false
            }
        }
    })
}

fn read_directory(
    path: &Path,
    progress: &mut Progress,
    send: &mut impl FnMut(DiscoveryEvent) -> bool,
) -> Option<Vec<(OsString, fs::FileType)>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) => {
            progress.error(path, err);
            return None;
        }
    };
    let mut result = Vec::new();
    for entry in entries {
        progress.entries += 1;
        match entry.and_then(|entry| entry.file_type().map(|kind| (entry.file_name(), kind))) {
            Ok((name, kind)) => {
                if kind.is_dir()
                    || matches!(
                        name.to_str(),
                        Some(
                            "Cargo.toml" | "package.json" | "pnpm-workspace.yaml" | "HEAD" | ".git"
                        )
                    )
                {
                    result.push((name, kind));
                }
            }
            Err(err) => progress.error(path, err),
        }
        if progress.entries.is_multiple_of(128) && !progress.send(send, false) {
            return None;
        }
    }
    Some(result)
}

struct Progress {
    entries: u64,
    io_errors: u64,
    last_sent: Instant,
    cancelled: bool,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            entries: 0,
            io_errors: 0,
            last_sent: Instant::now(),
            cancelled: false,
        }
    }
}

impl Progress {
    fn error(&mut self, path: &Path, error: impl std::fmt::Display) {
        self.io_errors += 1;
        log::warn!("Cannot search {}: {error}", path.display());
    }

    fn send(&mut self, send: &mut impl FnMut(DiscoveryEvent) -> bool, force: bool) -> bool {
        if force || self.last_sent.elapsed() >= Duration::from_millis(100) {
            self.cancelled = !send(DiscoveryEvent::Progress {
                entries: std::mem::take(&mut self.entries),
                io_errors: std::mem::take(&mut self.io_errors),
            });
            self.last_sent = Instant::now();
        }
        !self.cancelled
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use super::*;

    fn options() -> crate::WalkOptions {
        crate::WalkOptions {
            threads: 1,
            count_hard_links: false,
            apparent_size: true,
            cross_filesystems: true,
            ignore_dirs: BTreeSet::new(),
            ignore_patterns: None,
            metadata_options: crate::TraversalOptions::default(),
            base_dir: None,
        }
    }

    fn scan(
        input: Vec<PathBuf>,
        options: crate::WalkOptions,
        depth: Option<usize>,
    ) -> (Vec<PathBuf>, u64, u64) {
        let mut paths = Vec::new();
        let (mut entries, mut errors) = (0, 0);
        discover(input, options, depth, None, |event| {
            match event {
                DiscoveryEvent::Candidate { path, .. } => paths.push(path),
                DiscoveryEvent::Progress {
                    entries: count,
                    io_errors,
                } => {
                    entries += count;
                    errors += io_errors;
                }
            }
            true
        });
        paths.sort();
        (paths, entries, errors)
    }

    fn directory(root: &Path, path: &str) -> PathBuf {
        let path = root.join(path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Create `project/node_modules` beside the `package.json` that makes it a candidate.
    fn node_project(root: &Path, project: &str) -> PathBuf {
        let project = directory(root, project);
        fs::write(project.join("package.json"), "{}").unwrap();
        directory(&project, "node_modules")
    }

    #[test]
    fn matches_cleanup_names() {
        for name in [
            ".mypy_cache",
            ".pytest_cache",
            ".ruff_cache",
            ".tox",
            ".venv",
            ".zig-cache",
            "__pycache__",
            "node_modules",
            "target",
            "venv",
            "zig-cache",
            "zig-out",
        ] {
            assert!(is_cleanup_dir_name(OsStr::new(name)), "{name}");
        }
        for name in ["build", "dist", "Target", ".git", "project/target"] {
            assert!(!is_cleanup_dir_name(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn checks_markers_without_selecting_installed_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let node = node_project(root, "web");
        let nested = node_project(&node, "installed-package");
        let global = directory(root, "install/lib/node_modules");
        let workspace = directory(root, "workspace/node_modules");
        fs::write(workspace.parent().unwrap().join("pnpm-workspace.yaml"), "").unwrap();
        let venv = directory(root, "project/.venv");
        assert!(!has_cleanup_markers(&venv));
        fs::write(venv.join("pyvenv.cfg"), "").unwrap();

        for candidate in [&node, &workspace, &venv] {
            assert!(has_cleanup_markers(candidate), "{}", candidate.display());
        }
        let git_metadata = directory(root, ".git/__pycache__");
        for noncandidate in [&nested, &global, &git_metadata] {
            assert!(
                !has_cleanup_markers(noncandidate),
                "{}",
                noncandidate.display()
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn cleanup_markers_do_not_follow_directory_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cache = directory(root, "actual/__pycache__");
        let link = root.join("__pycache__");
        std::os::unix::fs::symlink(cache, &link).unwrap();
        assert!(!has_cleanup_markers(&link));
    }

    #[test]
    fn discovers_zig_caches_and_build_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("build.zig"), "").unwrap();
        fs::write(root.join("build.zig.zon"), "").unwrap();
        let mut expected = Vec::new();
        for name in [".zig-cache", "zig-cache", "zig-out"] {
            let path = directory(&root, name);
            directory(&path, "nested/.zig-cache");
            expected.push(path);
        }
        let (paths, _, errors) = scan(vec![root], options(), None);
        assert_eq!(paths, expected);
        assert_eq!(errors, 0);
    }

    #[test]
    fn discovers_qualified_directories_and_prunes_claimed_subtrees() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let node = node_project(&root, "web");
        directory(&node, "nested/node_modules");
        let target = directory(&root, "rust/target");
        fs::write(root.join("rust/Cargo.toml"), "").unwrap();
        let venv = directory(&root, "python/.venv");
        fs::write(venv.join("pyvenv.cfg"), "").unwrap();
        let cache = directory(&root, "misc/__pycache__");
        let below_target = node_project(&root, "ordinary/target/nested");
        let below_venv = node_project(&root, "ordinary/venv/nested");
        directory(&root, "ordinary/venv/pyvenv.cfg");
        directory(&root, "metadata/.git/node_modules");
        fs::write(root.join("target"), "a file is not a candidate").unwrap();
        assert_eq!(
            scan(vec![target.clone()], options(), Some(0)).0,
            vec![target.clone()]
        );
        let (paths, entries, errors) = scan(vec![root], options(), None);
        let mut expected = vec![node, target, venv, cache, below_target, below_venv];
        expected.sort();
        assert_eq!(paths, expected);
        assert!(entries > paths.len() as u64);
        assert_eq!(errors, 0);
    }

    #[test]
    fn node_modules_needs_a_project_manifest_and_prunes_installed_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // Node installations keep npm and global packages in `lib/node_modules`, with no
        // `package.json` beside it. Deleting it breaks npm for that Node version.
        let installation = directory(&root, "mise/installs/node/24.13.0/lib/node_modules");
        // npm itself is a package with a manifest, and its bundled dependencies sit beside it.
        let bundled = node_project(&installation, "npm");
        let zig_out = directory(&installation, "global-cli/zig-out");
        fs::write(directory(&zig_out, "bin").join("cli"), b"executable").unwrap();
        let case_variant = directory(&root, "other/lib/NODE_MODULES/global-cli/zig-out");
        let project = node_project(&root, "work/web");

        assert_eq!(scan(vec![root], options(), None).0, vec![project]);
        assert_eq!(
            scan(vec![installation], options(), None).0,
            Vec::<PathBuf>::new()
        );
        for path in [bundled, zig_out, case_variant] {
            let (paths, entries, errors) = scan(vec![path], options(), None);
            assert_eq!(paths, Vec::<PathBuf>::new());
            assert_eq!(entries, 1, "only the explicit input should be inspected");
            assert_eq!(errors, 0);
        }
    }

    #[test]
    fn discovers_pnpm_workspace_node_modules_without_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = directory(&root, "workspace");
        let modules = directory(&workspace, "node_modules");
        directory(&modules, ".pnpm");
        fs::write(
            workspace.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();
        directory(&root, "ordinary/pnpm-workspace.yaml");
        directory(&root, "ordinary/node_modules");

        assert_eq!(scan(vec![root], options(), None).0, vec![modules.clone()]);
        assert_eq!(
            scan(vec![modules.clone()], options(), Some(0)).0,
            vec![modules]
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_node_modules_needs_only_search_access_to_its_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let modules = node_project(&root, ".");
        let permissions = fs::metadata(&root).unwrap().permissions();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o100)).unwrap();
        let (paths, entries, errors) = scan(vec![modules.clone()], options(), Some(0));
        fs::set_permissions(&root, permissions).unwrap();

        assert_eq!(paths, vec![modules]);
        assert_eq!(
            entries, 2,
            "only the input and its manifest should be checked"
        );
        assert_eq!(errors, 0);
    }

    #[test]
    fn depth_limits_discovery_and_an_input_candidate_has_depth_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let direct = node_project(&root, ".");
        let nested = directory(&root, "project/__pycache__");
        assert_eq!(
            scan(vec![root.clone()], options(), Some(0)).0,
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            scan(vec![root.clone()], options(), Some(1)).0,
            vec![direct.clone()]
        );
        let mut expected = vec![direct.clone(), nested.clone()];
        expected.sort();
        assert_eq!(
            scan(vec![root.clone(), root.join("project")], options(), Some(1)).0,
            expected
        );
        assert_eq!(scan(vec![root], options(), None).0, expected);
        assert_eq!(
            scan(vec![direct.clone()], options(), Some(0)).0,
            vec![direct]
        );
    }

    #[test]
    fn overlapping_inputs_do_not_duplicate_or_nest_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let artifact = node_project(&root, "project");
        let nested = node_project(&artifact, "inner");
        assert_eq!(
            scan(
                vec![nested, artifact.clone(), root.clone(), root.join(".")],
                options(),
                None
            )
            .0,
            vec![artifact]
        );
    }

    #[test]
    fn exclusions_keep_the_original_search_root_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        node_project(&root, ".");
        let nested = node_project(&root, "project");
        directory(&root, "ignored/__pycache__");
        directory(&root, "bare.git/objects");
        directory(&root, "bare.git/refs");
        fs::write(root.join("bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        node_project(&root, "bare.git");
        let patterns = root.join("patterns");
        fs::write(&patterns, "/node_modules/\n").unwrap();
        let mut opts = options();
        opts.ignore_patterns = crate::IgnorePatterns::from_files(&[patterns]).unwrap();
        opts.ignore_dirs.insert(root.join("ignored"));
        assert_eq!(scan(vec![root], opts, None).0, vec![nested]);
    }

    #[test]
    fn refresh_uses_the_supplied_discovery_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let artifact = node_project(&root, "project");
        let project = root.join("project");
        let patterns = root.join("patterns");
        fs::write(&patterns, "/node_modules/\n").unwrap();
        let mut opts = options();
        opts.ignore_patterns = crate::IgnorePatterns::from_files(&[patterns]).unwrap();
        let mut found = false;
        discover(
            vec![artifact.clone()],
            opts.clone(),
            None,
            Some(project),
            |event| {
                found |= matches!(event, DiscoveryEvent::Candidate { .. });
                true
            },
        );
        assert!(!found, "refresh must not change the anchored pattern base");
        discover(
            vec![artifact.clone()],
            opts,
            None,
            Some(root.clone()),
            |event| {
                if let DiscoveryEvent::Candidate { path, search_root } = event {
                    assert_eq!(path, artifact);
                    assert_eq!(search_root, root);
                    found = true;
                }
                true
            },
        );
        assert!(found);
    }

    #[test]
    fn explicit_paths_inside_git_administration_are_pruned() {
        for marker in [".git", ".GIT", ".Git"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            directory(&root, &format!("{marker}/objects/node_modules"));
            let (paths, entries, errors) =
                scan(vec![root.join(marker).join("objects")], options(), None);
            assert_eq!(paths, Vec::<PathBuf>::new());
            assert_eq!(entries, 1);
            assert_eq!(errors, 0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_symlink_markers_are_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let real = directory(&root, "real/__pycache__");
        fs::write(root.join("package.json"), "{}").unwrap();
        symlink(root.join("real"), root.join("node_modules")).unwrap();
        directory(&root, "rust/target");
        fs::write(root.join("manifest"), "").unwrap();
        symlink(root.join("manifest"), root.join("rust/Cargo.toml")).unwrap();
        let venv = directory(&root, "python/venv");
        symlink(root.join("manifest"), venv.join("pyvenv.cfg")).unwrap();
        assert_eq!(scan(vec![root.clone()], options(), None).0, vec![real]);
        assert_eq!(
            scan(vec![root.join("node_modules")], options(), None).0,
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn progress_reports_empty_search_errors_and_allows_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("ordinary-file"), "").unwrap();
        let (paths, entries, errors) =
            scan(vec![root.clone(), root.join("missing")], options(), None);
        assert_eq!(paths, Vec::<PathBuf>::new());
        assert!(entries > 0);
        assert_eq!(errors, 1);
        directory(&root, "node_modules");
        let mut calls = 0;
        discover(vec![root], options(), None, None, |_| {
            calls += 1;
            false
        });
        assert_eq!(calls, 1);
    }
}
