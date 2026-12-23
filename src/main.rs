#![forbid(rust_2018_idioms, unsafe_code)]
use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory as _, FromArgMatches as _};
use dua::canonicalize_ignore_dirs;
use log::info;
use std::{
    fs, io,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process,
};

#[cfg(feature = "tui-crossplatform")]
use crate::interactive::input::{input_channel, input_channel_from_keys};
#[cfg(feature = "tui-crossplatform")]
use crate::interactive::terminal::TerminalApp;
#[cfg(feature = "tui-crossplatform")]
use crossterm::{
    execute,
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
#[cfg(feature = "tui-crossplatform")]
use tui::{Terminal, backend::CrosstermBackend};

#[cfg(feature = "tui-crossplatform")]
mod interactive;
mod options;

fn stderr_if_tty() -> Option<io::Stderr> {
    let stderr = io::stderr();
    if stderr.is_terminal() {
        Some(stderr)
    } else {
        None
    }
}

fn open_snapshot_file(path: &Path) -> Result<fs::File> {
    let file = fs::File::open(path)
        .with_context(|| format!("Could not open snapshot {}", path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("Snapshot {} is not a regular file", path.display());
    }
    Ok(file)
}

#[cfg(feature = "tui-crossplatform")]
fn read_snapshot_file(path: &Path) -> Result<dua::snapshot::Snapshot> {
    dua::snapshot::read(open_snapshot_file(path)?)
        .with_context(|| format!("Could not read snapshot {}", path.display()))
}

fn replay_snapshot_file(path: &Path) -> Result<dua::snapshot::Replay<fs::File>> {
    dua::snapshot::Replay::new(open_snapshot_file(path)?)
        .with_context(|| format!("Could not read snapshot {}", path.display()))
}

#[cfg(feature = "tui-crossplatform")]
struct InteractiveTerminalGuard {
    raw_mode: bool,
    alternate_screen: bool,
    focus_change: bool,
}

#[cfg(feature = "tui-crossplatform")]
impl Drop for InteractiveTerminalGuard {
    fn drop(&mut self) {
        if self.focus_change {
            crossterm::execute!(io::stderr(), crossterm::event::DisableFocusChange).ok();
        }
        crossterm::execute!(io::stderr(), crossterm::cursor::Show).ok();
        if self.raw_mode {
            crossterm::terminal::disable_raw_mode().ok();
        }
        if self.alternate_screen {
            crossterm::execute!(io::stderr(), crossterm::terminal::LeaveAlternateScreen).ok();
        }
    }
}

/// Replaces control characters (which can include terminal escape
/// sequences) with the Unicode replacement character if `stdout_is_terminal`.
fn marked_path_for_output(path: &Path, stdout_is_terminal: bool) -> std::borrow::Cow<'_, str> {
    let path = path.to_string_lossy();
    if stdout_is_terminal {
        path.chars()
            .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
            .collect::<String>()
            .into()
    } else {
        path
    }
}

fn main() -> Result<()> {
    use options::Command::{Aggregate, Completions, Config, Diff, Flamegraph, Stacks};
    #[cfg(feature = "tui-crossplatform")]
    use options::Command::{Clean, Interactive};

    let matches = options::Args::command().get_matches_from(wild::args_os());
    let global_traversal_options_used = traversal_options_on_command_line(&matches);
    let global_format_used =
        matches.value_source("format") == Some(clap::parser::ValueSource::CommandLine);
    let mut opt = options::Args::from_arg_matches(&matches)?;
    apply_command_line_precedence(&mut opt, &matches);

    if let Some(log_file) = &opt.log_file {
        log_panics::init();

        let log_output = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_file)?;

        fern::Dispatch::new()
            .level(log::LevelFilter::Debug)
            .format(|formatter_out, log_msg, log_rec| {
                let when = jiff::Zoned::now();
                formatter_out.finish(format_args!(
                    "[{} {} {}:{}] {}",
                    when.strftime("%Y-%m-%d %H:%M:%S%.3f %:z"),
                    log_rec.level(),
                    log_rec.file().unwrap_or("<unknown>"),
                    log_rec.line().unwrap_or(0),
                    log_msg
                ));
            })
            .chain(log_output)
            .apply()?;

        info!("dua options={opt:#?}");
    }

    let options::Args {
        command,
        traversal: global_traversal,
        log_file: _used_above,
    } = opt;

    let res = match command {
        #[cfg(feature = "tui-crossplatform")]
        Some(command @ (Interactive { .. } | Clean { .. })) => {
            let (
                subcommand_traversal,
                export,
                compression,
                import,
                no_entry_check,
                once,
                clean_depth,
            ) = match command {
                Interactive {
                    traversal,
                    export,
                    compression,
                    import,
                    no_entry_check,
                    once,
                } => (
                    traversal,
                    export,
                    compression,
                    import,
                    no_entry_check,
                    once,
                    None,
                ),
                Clean {
                    traversal,
                    depth,
                    no_entry_check,
                    once,
                } => (traversal, None, 0, None, no_entry_check, once, Some(depth)),
                _ => unreachable!("only terminal commands enter this arm"),
            };
            if import.is_some() && global_traversal_options_used {
                bail!("--import cannot be used with traversal options or input paths");
            }
            let export = export.map(std::path::absolute).transpose()?;
            let once_events = once
                .as_deref()
                .map(input_channel_from_keys)
                .transpose()
                .map_err(anyhow::Error::msg)?;
            let traversal = merge_traversal_args(&global_traversal, &subcommand_traversal);
            let config = dua::Config::load()?;
            let enable_focus_change = config.notifications.any_enabled();
            let byte_format = traversal.byte_format(&config);
            let snapshot_load_start = import.as_ref().map(|_| std::time::Instant::now());
            let snapshot = import.as_deref().map(read_snapshot_file).transpose()?;
            let snapshot_load_duration = snapshot_load_start.map(|start| start.elapsed());
            let read_only = snapshot.is_some();
            let implicit_starting_directory =
                !read_only && clean_depth.is_none() && traversal.scan.input.is_empty();
            let (input_paths, initial_traversal, walk_options, open_root) =
                if let Some(snapshot) = snapshot {
                    let input_paths = snapshot
                        .roots
                        .iter()
                        .map(|root| {
                            snapshot
                                .traversal
                                .tree
                                .name(*root)
                                .expect("snapshot root exists")
                                .into_owned()
                        })
                        .collect();
                    (
                        input_paths,
                        snapshot.traversal,
                        snapshot_walk_options(),
                        true,
                    )
                } else {
                    let mut walk_options = walk_options_from(&traversal.scan)?;
                    let (input_paths, open_root) = if clean_depth.is_some() {
                        (clean_input_paths(traversal.scan.input)?, false)
                    } else {
                        interactive_input_paths(traversal.scan.input, &mut walk_options)?
                    };
                    (
                        input_paths,
                        dua::traverse::Traversal::new(),
                        walk_options,
                        open_root,
                    )
                };

            let no_tty_msg = "Interactive mode requires a connected terminal";
            if !io::stderr().is_terminal() {
                return Err(anyhow!(no_tty_msg));
            }

            let mut stderr = io::stderr();
            let terminal_guard = if once_events.is_some() {
                InteractiveTerminalGuard {
                    raw_mode: false,
                    alternate_screen: false,
                    focus_change: false,
                }
            } else {
                enable_raw_mode().with_context(|| no_tty_msg)?;
                execute!(stderr, EnterAlternateScreen,).with_context(|| no_tty_msg)?;
                if enable_focus_change {
                    execute!(stderr, crossterm::event::EnableFocusChange)
                        .with_context(|| no_tty_msg)?;
                }
                InteractiveTerminalGuard {
                    raw_mode: true,
                    alternate_screen: true,
                    focus_change: enable_focus_change,
                }
            };
            let stderr = io::BufWriter::new(stderr);
            let mut terminal = Terminal::new(CrosstermBackend::new(stderr))
                .with_context(|| "Could not instantiate terminal")?;

            let mut app = TerminalApp::initialize(
                &mut terminal,
                walk_options,
                byte_format,
                !no_entry_check,
                input_paths,
                open_root,
                config,
                initial_traversal,
                snapshot_load_duration,
            )?;
            app.state.implicit_starting_directory = implicit_starting_directory;
            if let Some(depth) = clean_depth {
                app.traverse_clean(depth)?;
            } else if let Some(path) = export {
                app.traverse_and_export(path, (compression != 0).then_some(compression))?;
            } else if !read_only {
                app.traverse()?;
            }

            let res = match once_events {
                Some(events) => app.process_events_once(&mut terminal, events),
                None => app.process_events(
                    &mut terminal,
                    input_channel(app.state.terminal_focus.clone()),
                ),
            };

            let res = res.map(|r| (r, app.window.mark.take().map(|pane| pane.into_paths())));
            // Leak app memory to avoid having to wait for the hashmap to deallocate,
            // which causes a noticeable delay shortly before the the program exits anyway.
            std::mem::forget(app);

            drop(terminal);
            drop(terminal_guard);
            io::stderr().flush().ok();

            // Exit 'quickly' to avoid having to not have to deal with slightly different types in the other match branches
            let exit_code = match res {
                Ok((walk_result, paths)) => {
                    if let Some(paths) = paths {
                        let stdout_is_terminal = io::stdout().is_terminal();
                        for path in paths {
                            println!("{}", marked_path_for_output(&path, stdout_is_terminal));
                        }
                    }
                    walk_result.to_exit_code()
                }
                Err(err) => {
                    eprintln!("{err:#}");
                    1
                }
            };
            std::process::exit(exit_code);
        }
        Some(Diff {
            old,
            new,
            format,
            directories_only,
            prefix,
            depth,
            summary_limit,
        }) => {
            if global_traversal_options_used {
                bail!("diff cannot be used with traversal options or input paths");
            }
            let (old_replay, new_replay) = std::thread::scope(|scope| {
                let old_replay = scope.spawn(|| replay_snapshot_file(&old));
                let new_replay = scope.spawn(|| replay_snapshot_file(&new));
                (old_replay.join(), new_replay.join())
            });
            let mut old = old_replay.map_err(|_| anyhow!("old snapshot reader panicked"))??;
            let mut new = new_replay.map_err(|_| anyhow!("new snapshot reader panicked"))??;
            let mut display = global_traversal.clone();
            display.format = format.or(display.format);
            let byte_format = display.byte_format(&dua::Config::load()?);
            let stdout = io::stdout();
            let out_is_terminal = stdout.is_terminal();
            dua::diff_snapshots(
                (stdout.lock(), out_is_terminal),
                &mut old,
                &mut new,
                byte_format,
                directories_only,
                prefix.as_deref(),
                depth.map(|depth| depth.saturating_sub(1)),
                summary_limit,
            )?;
            dua::WalkResult::default()
        }
        Some(Stacks { args }) => {
            if global_format_used {
                bail!("stacks cannot be used with --format");
            }
            let stdout = io::stdout();
            run_stacks(
                &global_traversal.scan,
                global_traversal_options_used,
                args,
                stdout.lock(),
            )?
        }
        Some(Flamegraph {
            args,
            output,
            palette,
            width,
            min_width,
            title,
            inverted,
        }) => {
            if global_format_used {
                bail!("flamegraph cannot be used with --format");
            }
            let output = output.map(std::path::absolute).transpose()?;
            let open = output.is_none();
            let mut stacks = Vec::new();
            let result = run_stacks(
                &global_traversal.scan,
                global_traversal_options_used,
                args,
                &mut stacks,
            )?;
            let mut options = inferno::flamegraph::Options::default();
            options.colors = palette;
            options.image_width = width;
            options.min_width = min_width;
            options.title = title;
            options.direction = if inverted {
                inferno::flamegraph::Direction::Inverted
            } else {
                inferno::flamegraph::Direction::Straight
            };
            "bytes".clone_into(&mut options.count_name);
            "Path:".clone_into(&mut options.name_type);
            let path = write_flamegraph(stacks, output, &mut options)?;
            if open {
                open::that(&path)
                    .with_context(|| format!("Could not open flame graph {}", path.display()))?;
            }
            result
        }
        Some(Aggregate {
            traversal: subcommand_traversal,
            import,
            no_total,
            no_sort,
            statistics,
            stack,
            depth,
        }) => {
            if stack {
                let stdout = io::stdout();
                run_stacks(
                    &global_traversal.scan,
                    global_traversal_options_used,
                    options::StackArgs {
                        traversal: subcommand_traversal.scan,
                        import,
                        depth,
                    },
                    stdout.lock(),
                )?
            } else {
                if import.is_some() && global_traversal_options_used {
                    bail!("--import cannot be used with traversal options or input paths");
                }
                let traversal = merge_traversal_args(&global_traversal, &subcommand_traversal);
                if let Some(path) = import {
                    let mut replay = replay_snapshot_file(&path)?;
                    writeln!(
                        io::stderr(),
                        "Results are from a traversal snapshot; no filesystem traversal was performed"
                    )
                    .ok();
                    let stdout = io::stdout();
                    let config = dua::Config::load()?;
                    let byte_format = traversal.byte_format(&config);
                    let out_supports_colors = stdout.is_terminal();
                    if let Some(depth) = depth {
                        // Batch tree output before sending it to line-buffered stdout.
                        let mut out = io::BufWriter::new(stdout.lock());
                        let result = dua::aggregate_tree_from_replay(
                            (&mut out, out_supports_colors),
                            &mut replay,
                            byte_format,
                            depth.saturating_sub(1),
                            !no_total,
                            !no_sort,
                        )?;
                        out.flush()?;
                        result
                    } else {
                        dua::aggregate_replay(
                            (stdout.lock(), out_supports_colors),
                            &mut replay,
                            !no_total,
                            !no_sort,
                            byte_format,
                        )?
                    }
                } else {
                    let mut walk_options = walk_options_from(&traversal.scan)?;
                    if let Some(depth) = depth {
                        let config = dua::Config::load()?;
                        let byte_format = traversal.byte_format(&config);
                        let (paths, _expanded_root) =
                            extract_paths_maybe_set_cwd(traversal.scan.input, &mut walk_options)?;
                        let stdout = io::stdout();
                        let out_supports_colors = stdout.is_terminal();
                        let mut out = io::BufWriter::new(stdout.lock());
                        let result = dua::aggregate_tree(
                            (&mut out, out_supports_colors),
                            stderr_if_tty(),
                            walk_options,
                            byte_format,
                            paths,
                            depth.saturating_sub(1),
                            !no_total,
                            !no_sort,
                        )?;
                        out.flush()?;
                        result
                    } else {
                        let config = dua::Config::load()?;
                        let byte_format = traversal.byte_format(&config);
                        let inputs = extract_aggregate_inputs_maybe_set_cwd(
                            traversal.scan.input,
                            &mut walk_options,
                        )?;
                        run_aggregation(
                            inputs,
                            walk_options,
                            !no_total,
                            !no_sort,
                            byte_format,
                            statistics,
                        )?
                    }
                }
            }
        }
        Some(Completions { shell }) => {
            let mut cmd = options::Args::command();
            let dua = cmd.get_name().to_string();
            clap_complete::generate(shell, &mut cmd, dua, &mut io::stdout());
            return Ok(());
        }
        Some(Config { command }) => match command {
            options::ConfigCommand::Edit => {
                edit_config()?;
                return Ok(());
            }
            options::ConfigCommand::ShowDefault { reset_with_default } => {
                show_default_config(reset_with_default)?;
                return Ok(());
            }
        },
        None => {
            let config = dua::Config::load()?;
            let byte_format = global_traversal.byte_format(&config);
            let mut walk_options = walk_options_from(&global_traversal.scan)?;
            let inputs = extract_aggregate_inputs_maybe_set_cwd(
                global_traversal.scan.input,
                &mut walk_options,
            )?;
            run_aggregation(inputs, walk_options, true, true, byte_format, false)?
        }
    };

    process::exit(res.to_exit_code());
}

fn run_stacks(
    global: &options::ScanArgs,
    global_options_used: bool,
    args: options::StackArgs,
    out: impl io::Write,
) -> Result<dua::WalkResult> {
    let options::StackArgs {
        traversal,
        import,
        depth,
    } = args;
    let max_depth = depth.map(|depth| depth.saturating_sub(1));
    if let Some(path) = import {
        if global_options_used {
            bail!("--import cannot be used with traversal options or input paths");
        }
        let mut replay = replay_snapshot_file(&path)?;
        writeln!(
            io::stderr(),
            "Results are from a traversal snapshot; no filesystem traversal was performed"
        )
        .ok();
        dua::stacks_from_replay(out, &mut replay, max_depth)
    } else {
        let traversal = merge_scan_args(global, &traversal);
        let mut walk_options = walk_options_from(&traversal)?;
        let (inputs, _expanded_root) =
            extract_paths_maybe_set_cwd(traversal.input, &mut walk_options)?;
        dua::stacks(out, stderr_if_tty(), walk_options, inputs, max_depth)
    }
}

fn write_flamegraph(
    stacks: Vec<u8>,
    output: Option<PathBuf>,
    options: &mut inferno::flamegraph::Options<'_>,
) -> Result<PathBuf> {
    // Zero-sized entries are omitted from folded stacks, and inferno writes an error SVG for empty input.
    if stacks.is_empty() {
        bail!("No disk usage to render as a flame graph");
    }
    let stacks = String::from_utf8(stacks).expect("folded stacks are valid UTF-8");
    if let Some(path) = output {
        let file = fs::File::create(&path)
            .with_context(|| format!("Could not create flame graph {}", path.display()))?;
        inferno::flamegraph::from_lines(options, stacks.lines(), file)
            .with_context(|| format!("Could not write flame graph {}", path.display()))?;
        Ok(path)
    } else {
        let mut file = tempfile::Builder::new()
            .prefix("dua-flamegraph-")
            .suffix(".svg")
            .tempfile()
            .context("Could not create temporary flame graph")?;
        inferno::flamegraph::from_lines(options, stacks.lines(), &mut file)
            .with_context(|| format!("Could not write flame graph {}", file.path().display()))?;
        let (file, path) = file
            .keep()
            .context("Could not retain temporary flame graph")?;
        drop(file);
        Ok(path)
    }
}

enum AggregateInputs {
    Paths(Vec<PathBuf>),
    #[cfg(any(windows, target_os = "macos"))]
    Entries(Vec<dua_core::Entry>),
}

fn run_aggregation(
    inputs: AggregateInputs,
    walk_options: dua::WalkOptions,
    compute_total: bool,
    sort_by_size_in_bytes: bool,
    byte_format: dua::ByteFormat,
    show_statistics: bool,
) -> Result<dua::WalkResult> {
    let stdout = io::stdout();
    let out_supports_colors = stdout.is_terminal();
    let stdout_locked = stdout.lock();
    let (result, statistics) = match inputs {
        AggregateInputs::Paths(paths) => dua::aggregate(
            (stdout_locked, out_supports_colors),
            stderr_if_tty(),
            walk_options,
            compute_total,
            sort_by_size_in_bytes,
            byte_format,
            paths,
        ),
        #[cfg(any(windows, target_os = "macos"))]
        AggregateInputs::Entries(entries) => dua::aggregate_entries(
            (stdout_locked, out_supports_colors),
            stderr_if_tty(),
            walk_options,
            compute_total,
            sort_by_size_in_bytes,
            byte_format,
            entries,
        ),
    }?;
    if show_statistics {
        writeln!(io::stderr(), "{statistics:?}").ok();
    }

    Ok(result)
}

fn is_default_ignore_dirs(list: &[PathBuf]) -> bool {
    let defaults = options::DEFAULT_IGNORE_DIRS;
    list.len() == defaults.len()
        && list
            .iter()
            .zip(defaults)
            .all(|(input, default)| input == Path::new(default))
}

fn traversal_options_on_command_line(matches: &clap::ArgMatches) -> bool {
    let used = [
        "threads",
        "apparent_size",
        "count_hard_links",
        "stay_on_filesystem",
        "ignore_dirs",
        "ignore_from",
        "input",
    ]
    .into_iter()
    .any(|id| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine));
    #[cfg(target_os = "macos")]
    let used = used
        || matches.value_source("deduplicate_apfs_clones")
            == Some(clap::parser::ValueSource::CommandLine);
    used
}

/// Both levels read the same environment. Keep explicit options ahead of it, even when
/// the value typed at the root equals the default used by the merge below.
fn apply_command_line_precedence(args: &mut options::Args, matches: &clap::ArgMatches) {
    use clap::parser::ValueSource::{CommandLine, EnvVariable};

    let Some((_, sub)) = matches.subcommand() else {
        return;
    };
    let Some(scan) = args.command.as_mut().and_then(options::Command::scan_mut) else {
        return;
    };
    let root = &mut args.traversal.scan;
    // Stacks and flamegraph have no format option.
    if matches.value_source("format") == Some(EnvVariable)
        && sub.try_contains_id("format").is_ok()
        && sub.value_source("format") == Some(CommandLine)
    {
        args.traversal.format = None;
    }
    if matches.value_source("threads") == Some(CommandLine) {
        scan.threads = root.threads;
    } else if sub.value_source("threads") == Some(CommandLine) {
        root.threads = scan.threads;
    }
    if matches.value_source("ignore_dirs") == Some(CommandLine) {
        scan.ignore_dirs.clone_from(&root.ignore_dirs);
    } else if sub.value_source("ignore_dirs") == Some(CommandLine) {
        root.ignore_dirs.clone_from(&scan.ignore_dirs);
    }
    // Explicit files on both sides are cumulative. Read an environment file only once.
    if sub.value_source("ignore_from") == Some(EnvVariable) {
        scan.ignore_from.clear();
    } else if matches.value_source("ignore_from") == Some(EnvVariable) {
        root.ignore_from.clear();
    }
}

#[cfg(feature = "tui-crossplatform")]
fn snapshot_walk_options() -> dua::WalkOptions {
    dua::WalkOptions {
        threads: 1,
        apparent_size: false,
        count_hard_links: false,
        cross_filesystems: true,
        ignore_dirs: std::collections::BTreeSet::new(),
        ignore_patterns: None,
        metadata_options: dua::TraversalOptions::default(),
        base_dir: None,
    }
}

fn merge_traversal_args(
    global: &options::TraversalArgs,
    subcommand: &options::TraversalArgs,
) -> options::TraversalArgs {
    options::TraversalArgs {
        scan: merge_scan_args(&global.scan, &subcommand.scan),
        format: global.format.or(subcommand.format),
    }
}

fn merge_scan_args(
    global: &options::ScanArgs,
    subcommand: &options::ScanArgs,
) -> options::ScanArgs {
    options::ScanArgs {
        threads: if global.threads == options::DEFAULT_THREADS {
            subcommand.threads
        } else {
            global.threads
        },
        apparent_size: global.apparent_size || subcommand.apparent_size,
        count_hard_links: global.count_hard_links || subcommand.count_hard_links,
        #[cfg(target_os = "macos")]
        deduplicate_apfs_clones: global.deduplicate_apfs_clones
            || subcommand.deduplicate_apfs_clones,
        stay_on_filesystem: global.stay_on_filesystem || subcommand.stay_on_filesystem,
        ignore_dirs: if is_default_ignore_dirs(&global.ignore_dirs) {
            subcommand.ignore_dirs.clone()
        } else {
            global.ignore_dirs.clone()
        },
        ignore_from: global
            .ignore_from
            .iter()
            .chain(&subcommand.ignore_from)
            .cloned()
            .collect(),
        input: subcommand.input.clone(),
    }
}

fn walk_options_from(traversal: &options::ScanArgs) -> Result<dua::WalkOptions> {
    let mut walk_options = dua::WalkOptions {
        threads: traversal.threads,
        apparent_size: traversal.apparent_size,
        count_hard_links: traversal.count_hard_links,
        cross_filesystems: !traversal.stay_on_filesystem,
        ignore_dirs: canonicalize_ignore_dirs(&traversal.ignore_dirs),
        ignore_patterns: dua::IgnorePatterns::from_files(&traversal.ignore_from)?,
        metadata_options: dua::TraversalOptions::default(),
        base_dir: None,
    };
    #[cfg(target_os = "macos")]
    {
        walk_options.metadata_options.apfs_clone_metadata =
            traversal.deduplicate_apfs_clones && !traversal.apparent_size;
    }

    if walk_options.threads == 0 {
        walk_options.threads = num_cpus::get();
    }

    Ok(walk_options)
}

/// Change the working directory to `path`, returning `None` on success.
///
/// On Windows, `ERROR_FILENAME_EXCED_RANGE` (os error 206) can prevent entering a
/// directory that is still traversable. In that case, leave the working directory
/// unchanged and return the absolute path for callers to expand into inputs instead.
/// All other errors are propagated.
fn set_current_dir(path: &Path) -> io::Result<Option<PathBuf>> {
    #[cfg(windows)]
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;

    match std::env::set_current_dir(path) {
        Ok(()) => Ok(None),
        #[cfg(windows)]
        Err(err) if err.raw_os_error() == Some(ERROR_FILENAME_EXCED_RANGE) => {
            std::path::absolute(path).map(Some)
        }
        Err(err) => Err(err),
    }
}

fn extract_aggregate_inputs_maybe_set_cwd(
    paths: Vec<PathBuf>,
    walk_options: &mut dua::WalkOptions,
) -> Result<AggregateInputs, io::Error> {
    #[cfg(any(windows, target_os = "macos"))]
    if paths.is_empty() || paths.len() == 1 && paths[0].is_dir() {
        if let Some(path) = paths.first()
            && set_current_dir(path)?.is_some()
        {
            return extract_paths_maybe_set_cwd(paths, walk_options)
                .map(|(paths, _root)| AggregateInputs::Paths(paths));
        }

        let cwd = std::env::current_dir()?;
        #[cfg(target_os = "macos")]
        let cwd_device = (!walk_options.cross_filesystems)
            .then(|| device_id(&cwd).ok())
            .flatten();
        let parent_path: std::sync::Arc<Path> = Path::new("").into();
        let mut selected_entries = Vec::new();

        for entry in dua_core::read_dir(Path::new("."), walk_options.metadata_options)? {
            let mut entry = entry?;
            if entry.file_type.is_symlink() {
                continue;
            }
            entry.parent_path = std::sync::Arc::clone(&parent_path);

            #[cfg(target_os = "macos")]
            if let Some(cwd_device) = cwd_device {
                let same_device = entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.as_ref().ok())
                    .map_or_else(
                        || device_id(&entry.path()).map_or(true, |device| device == cwd_device),
                        |metadata| metadata.dev() == cwd_device,
                    );
                if !same_device {
                    continue;
                }
            }

            if walk_options
                .ignore_patterns
                .as_ref()
                .is_some_and(|patterns| {
                    patterns.is_excluded(Path::new(&entry.file_name), entry.file_type.is_dir())
                })
            {
                continue;
            }

            if walk_options.is_ignored_directory(Path::new(&entry.file_name), &cwd) {
                continue;
            }

            selected_entries.push(entry);
        }
        selected_entries.sort_by(|left, right| left.file_name.cmp(&right.file_name));
        return Ok(AggregateInputs::Entries(selected_entries));
    }

    extract_paths_maybe_set_cwd(paths, walk_options)
        .map(|(paths, _root)| AggregateInputs::Paths(paths))
}

fn extract_paths_maybe_set_cwd(
    mut paths: Vec<PathBuf>,
    walk_options: &mut dua::WalkOptions,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), io::Error> {
    let cross_filesystems = walk_options.cross_filesystems;
    // Paths were explicitly passed by the user on the command-line; per `--ignore-dirs`'s
    // documented behavior, these are never subject to `-i`/`--ignore-dirs` filtering, only
    // paths that we ourselves expand into roots below are.
    let paths_were_expanded = paths.is_empty() || (paths.len() == 1 && paths[0].is_dir());
    // Changing into a sole directory input keeps the reported paths short.
    let expanded_root = if paths.len() == 1 && paths[0].is_dir() {
        let root = set_current_dir(&paths[0])?;
        paths.clear();
        root
    } else {
        None
    };
    // Downstream traversals must resolve ignore patterns as if the expanded directory
    // had been entered - record it as their working-directory stand-in.
    walk_options.base_dir.clone_from(&expanded_root);
    let cwd = std::env::current_dir()?;
    // With an expanded root, the working directory is unchanged, so its entries are
    // resolved against the root instead for the ignore checks below.
    let base_dir = expanded_root.as_deref().unwrap_or(&cwd);
    let cwd_device = device_id(base_dir).ok();

    let paths = if paths.is_empty() {
        let paths = match &expanded_root {
            Some(root) => dirlist(root)?,
            None => cwd_dirlist()?,
        };
        match cwd_device {
            Some(cwd_device) if !cross_filesystems => paths
                .into_iter()
                .filter(|path| device_id(path).map_or(true, |device| device == cwd_device))
                .collect(),
            _ => paths,
        }
    } else {
        paths
    };

    // Drop excluded top-level paths here rather than during the walk, so they are left out of the
    // report entirely instead of showing up as being empty.
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| {
            walk_options
                .ignore_patterns
                .as_ref()
                .is_none_or(|patterns| !patterns.excludes_input_path(path, base_dir))
        })
        .filter(|path| !paths_were_expanded || !walk_options.is_ignored_directory(path, base_dir))
        .collect();
    Ok((paths, expanded_root))
}

#[cfg(feature = "tui-crossplatform")]
fn interactive_input_paths(
    paths: Vec<PathBuf>,
    walk_options: &mut dua::WalkOptions,
) -> io::Result<(Vec<PathBuf>, bool)> {
    let root = match paths.as_slice() {
        [] => std::env::current_dir()?,
        [path] if path.is_dir() => {
            let base_dir = set_current_dir(path)?;
            let root = base_dir
                .as_ref()
                .map_or_else(std::env::current_dir, |path| Ok(path.clone()))?;
            walk_options.base_dir = base_dir;
            root
        }
        _ => {
            let (paths, _) = extract_paths_maybe_set_cwd(paths, walk_options)?;
            return Ok((paths, false));
        }
    };
    Ok((vec![root], true))
}

#[cfg(feature = "tui-crossplatform")]
fn clean_input_paths(mut paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }
    paths
        .into_iter()
        .map(|path| {
            let path = std::path::absolute(path)?;
            if !path
                .symlink_metadata()
                .with_context(|| format!("Could not read clean input {}", path.display()))?
                .is_dir()
            {
                bail!("Clean input {} is not a directory", path.display());
            }
            Ok(path)
        })
        .collect()
}

#[cfg(unix)]
fn device_id(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    path.metadata().map(|metadata| metadata.dev())
}

#[cfg(not(unix))]
fn device_id(_path: &Path) -> io::Result<u64> {
    Ok(0)
}

fn cwd_dirlist() -> Result<Vec<PathBuf>, io::Error> {
    Ok(dirlist(Path::new("."))?
        .into_iter()
        .filter_map(|path| path.strip_prefix(".").ok().map(ToOwned::to_owned))
        .collect())
}

/// List sorted, non-symlink entries of `dir`, keeping `dir` as the prefix of each
/// returned path so the entries remain usable without changing the working directory.
/// The directory's path is added to errors for context.
fn dirlist(dir: &Path) -> Result<Vec<PathBuf>, io::Error> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", dir.display())))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            !path
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
        })
        .collect();
    entries.sort();
    Ok(entries)
}

fn edit_config() -> Result<()> {
    let path = dua::Config::path()?;

    ensure_default_config_file(&path)?;

    let editor = std::env::var("EDITOR").map_err(|_| {
        anyhow!(
            "$EDITOR is not set or is illformed UTF8. Created default configuration at {}",
            path.display()
        )
    })?;

    let Some(mut editor_parts) = shlex::split(&editor) else {
        return Err(anyhow!(
            "$EDITOR has invalid shell quoting. Created default configuration at {}",
            path.display()
        ));
    };

    if editor_parts.is_empty() {
        bail!(
            "$EDITOR is empty. Created default configuration at {}",
            path.display()
        )
    }

    let editor_program = editor_parts.remove(0);
    let status = std::process::Command::new(&editor_program)
        .args(editor_parts)
        .arg(&path)
        .status()
        .with_context(|| {
            format!(
                "Failed to launch editor {editor_program:?} (from $EDITOR={editor:?}) for {}",
                path.display()
            )
        })?;

    if status.success() {
        println!("Successfully edited '{}'", path.display());
        return Ok(());
    }

    Err(anyhow!(
        "Editor {editor_program:?} (from $EDITOR={editor:?}) exited with status {status} while editing {}",
        path.display()
    ))
}

fn show_default_config(overwrite_with_default: bool) -> Result<()> {
    print!("{}", dua::Config::default_file_content());

    if overwrite_with_default {
        let path = dua::Config::path()?;
        write_default_config_file(&path)?;
        eprintln!("Reset configuration at '{}'", path.display());
    }

    Ok(())
}

fn ensure_default_config_file(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }

    write_default_config_file(path)
}

fn write_default_config_file(path: &Path) -> Result<()> {
    if let Some(parent_dir) = path.parent() {
        fs::create_dir_all(parent_dir).with_context(|| {
            format!(
                "Could not create configuration directory {}",
                parent_dir.display()
            )
        })?;
    }

    fs::write(path, dua::Config::default_file_content()).with_context(|| {
        format!(
            "Could not write default configuration to {}",
            path.display()
        )
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::traversal_options_on_command_line;
    use super::{
        marked_path_for_output, merge_traversal_args, write_default_config_file, write_flamegraph,
    };
    use clap::CommandFactory as _;
    use std::fs;
    use std::path::PathBuf;

    fn scan_args() -> super::options::ScanArgs {
        super::options::ScanArgs {
            threads: super::options::DEFAULT_THREADS,
            apparent_size: false,
            count_hard_links: false,
            #[cfg(target_os = "macos")]
            deduplicate_apfs_clones: false,
            stay_on_filesystem: false,
            ignore_dirs: vec![],
            ignore_from: vec![],
            input: vec![],
        }
    }

    fn traversal_args() -> super::options::TraversalArgs {
        super::options::TraversalArgs {
            scan: scan_args(),
            format: None,
        }
    }

    #[test]
    fn marked_paths_are_only_sanitized_for_terminals() {
        let path = std::path::Path::new("marked\t\x1b[31m");

        assert_eq!(
            marked_path_for_output(path, false),
            "marked\t\x1b[31m",
            "TAB and ESC control characters are preserved for redirected output"
        );
        assert_eq!(
            marked_path_for_output(path, true),
            "marked��[31m",
            "TAB and ESC control characters are sanitized for terminal output"
        );
    }

    #[cfg(feature = "tui-crossplatform")]
    #[test]
    fn clean_inputs_keep_the_working_directory_and_reject_files() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            super::clean_input_paths(vec![]).unwrap(),
            std::slice::from_ref(&cwd)
        );
        let fixture = tempfile::tempdir().unwrap();
        let directory = fixture.path().join("project");
        fs::create_dir(&directory).unwrap();
        assert_eq!(
            super::clean_input_paths(vec![directory.clone()]).unwrap(),
            [directory]
        );
        let file = fixture.path().join("file");
        fs::write(&file, b"source").unwrap();
        assert!(super::clean_input_paths(vec![file]).is_err());
        assert_eq!(std::env::current_dir().unwrap(), cwd);
    }

    #[cfg(feature = "tui-crossplatform")]
    #[test]
    fn interactive_import_rejects_global_traversal_options() {
        let threads = super::options::DEFAULT_THREADS.to_string();
        let matches = super::options::Args::command()
            .try_get_matches_from([
                "dua",
                "--threads",
                &threads,
                "interactive",
                "--import",
                "scan.dua",
            ])
            .expect("parent traversal options parse before the subcommand");

        assert!(traversal_options_on_command_line(&matches));
    }

    #[test]
    fn aggregate_import_rejects_global_traversal_options() {
        let threads = super::options::DEFAULT_THREADS.to_string();
        let matches = super::options::Args::command()
            .try_get_matches_from([
                "dua",
                "--threads",
                &threads,
                "aggregate",
                "--import",
                "scan.dua",
            ])
            .expect("parent traversal options parse before the subcommand");

        assert!(traversal_options_on_command_line(&matches));
    }

    #[test]
    fn diff_rejects_global_traversal_options_but_accepts_format() {
        let threads = super::options::DEFAULT_THREADS.to_string();
        let matches = super::options::Args::command()
            .try_get_matches_from(["dua", "--threads", &threads, "diff", "old.dua", "new.dua"])
            .expect("parent traversal options parse before the subcommand");
        assert!(traversal_options_on_command_line(&matches));

        let matches = super::options::Args::command()
            .try_get_matches_from(["dua", "--format", "bytes", "diff", "old.dua", "new.dua"])
            .expect("format parses before the subcommand");
        assert!(!traversal_options_on_command_line(&matches));
    }

    #[test]
    fn write_default_config_file_overwrites_existing_config() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("dua-cli").join("config.toml");
        fs::create_dir_all(path.parent().expect("config parent")).expect("config directory");
        fs::write(&path, "old config").expect("existing config");

        write_default_config_file(&path).expect("default config written");

        assert_eq!(
            fs::read_to_string(&path).expect("default config"),
            dua::Config::default_file_content()
        );
    }

    #[test]
    fn empty_flamegraphs_are_rejected_with_and_without_explicit_output() {
        let dir = tempfile::tempdir().expect("temporary directory");
        for output in [None, Some(dir.path().join("usage.svg"))] {
            let error = write_flamegraph(
                Vec::new(),
                output,
                &mut inferno::flamegraph::Options::default(),
            )
            .expect_err("empty stacks cannot be rendered");
            assert_eq!(
                error.to_string(),
                "No disk usage to render as a flame graph"
            );
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn writes_explicit_and_temporary_flamegraphs() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let explicit = dir.path().join("usage.svg");
        let mut options = inferno::flamegraph::Options::default();
        let path = write_flamegraph(
            b"root;child 4\n".to_vec(),
            Some(explicit.clone()),
            &mut options,
        )
        .expect("explicit flame graph");
        assert_eq!(path, explicit);
        assert!(fs::read_to_string(&path).unwrap().contains("child"));

        let mut options = inferno::flamegraph::Options::default();
        let path = write_flamegraph(b"root;child 4\n".to_vec(), None, &mut options)
            .expect("temporary flame graph");
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("svg"));
        assert!(fs::read_to_string(&path).unwrap().contains("<svg"));
        fs::remove_file(path).expect("remove retained temporary flame graph");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn walk_options_only_request_apfs_clones_for_allocated_size() {
        for (apparent_size, deduplicate_apfs_clones, expected_clone_metadata) in [
            (false, false, false),
            (false, true, true),
            (true, false, false),
            (true, true, false),
        ] {
            let mut traversal = scan_args();
            traversal.threads = 1;
            traversal.apparent_size = apparent_size;
            traversal.deduplicate_apfs_clones = deduplicate_apfs_clones;
            let walk_options =
                super::walk_options_from(&traversal).expect("valid traversal options");

            assert_eq!(
                walk_options.metadata_options.apfs_clone_metadata, expected_clone_metadata,
                "APFS clone metadata is unnecessary for apparent sizes, which use logical file lengths\n\
                 apparent_size={apparent_size}\n\
                 deduplicate_apfs_clones={deduplicate_apfs_clones}"
            );
        }
    }

    #[test]
    fn merge_traversal_args_prefers_global_threads() {
        let custom_threads = super::options::DEFAULT_THREADS + 1;
        let mut global = traversal_args();
        global.scan.threads = custom_threads;
        global.scan.apparent_size = true;
        global.scan.ignore_from = vec![PathBuf::from("global-ignore")];

        let mut subcommand = traversal_args();
        subcommand.scan.threads = 2;
        subcommand.scan.count_hard_links = true;
        subcommand.scan.stay_on_filesystem = true;
        subcommand.scan.ignore_from = vec![PathBuf::from("subcommand-ignore")];
        subcommand.scan.input = vec![PathBuf::from("subcommand-input")];

        let merged = merge_traversal_args(&global, &subcommand);

        assert_eq!(merged.scan.threads, custom_threads);
        assert_eq!(merged.scan.input, subcommand.scan.input);
        assert_eq!(
            merged.scan.ignore_from,
            [
                PathBuf::from("global-ignore"),
                PathBuf::from("subcommand-ignore")
            ]
        );
    }

    #[test]
    fn merge_traversal_args_uses_subcommand_threads_when_global_is_default() {
        let global = traversal_args();
        let mut subcommand = traversal_args();
        subcommand.scan.threads = 6;

        let merged = merge_traversal_args(&global, &subcommand);

        assert_eq!(merged.scan.threads, 6);
    }

    #[test]
    fn merge_traversal_args_uses_global_format_and_or_booleans() {
        let mut global = traversal_args();
        global.format = Some(super::options::ByteFormat::MB);
        global.scan.apparent_size = true;
        #[cfg(target_os = "macos")]
        {
            global.scan.deduplicate_apfs_clones = true;
        }
        global.scan.stay_on_filesystem = true;

        let mut subcommand = traversal_args();
        subcommand.scan.threads = 4;
        subcommand.format = Some(super::options::ByteFormat::GB);
        subcommand.scan.count_hard_links = true;

        let merged = merge_traversal_args(&global, &subcommand);

        assert_eq!(merged.format, Some(super::options::ByteFormat::MB));
        assert!(merged.scan.apparent_size);
        assert!(merged.scan.count_hard_links);
        #[cfg(target_os = "macos")]
        assert!(merged.scan.deduplicate_apfs_clones);
        assert!(merged.scan.stay_on_filesystem);
    }

    #[test]
    fn merge_traversal_args_prefers_global_ignore_dirs_when_custom() {
        let mut global = traversal_args();
        global.scan.ignore_dirs = vec![PathBuf::from("/custom-global-ignore")];
        let mut subcommand = traversal_args();
        subcommand.scan.ignore_dirs = vec![PathBuf::from("/custom-subcommand-ignore")];

        let merged = merge_traversal_args(&global, &subcommand);

        assert_eq!(merged.scan.ignore_dirs, global.scan.ignore_dirs);
    }

    #[test]
    fn merge_traversal_args_uses_subcommand_ignore_dirs_when_global_is_default() {
        let mut global = traversal_args();
        global.scan.ignore_dirs = super::options::DEFAULT_IGNORE_DIRS
            .iter()
            .map(PathBuf::from)
            .collect();
        let mut subcommand = traversal_args();
        subcommand.scan.ignore_dirs = vec![PathBuf::from("/custom-subcommand-ignore")];

        let merged = merge_traversal_args(&global, &subcommand);

        assert_eq!(merged.scan.ignore_dirs, subcommand.scan.ignore_dirs);
    }

    #[cfg(unix)]
    #[test]
    fn directory_change_errors_are_propagated_on_unix() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let file = root.join("file.txt");
        fs::write(&file, b"data").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let mut options = super::walk_options_from(&scan_args()).unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o400)).unwrap();
        if file.metadata().is_ok() {
            // Privileged users can bypass the missing search permission.
            fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let results = [
            super::extract_paths_maybe_set_cwd(vec![root.to_owned()], &mut options).map(|_| ()),
            super::extract_aggregate_inputs_maybe_set_cwd(vec![root.to_owned()], &mut options)
                .map(|_| ()),
        ];
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(std::env::current_dir().unwrap(), cwd);
        for result in results {
            assert_eq!(
                result.expect_err("directory change must fail").kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }

    /// `set_current_dir` enforces `MAX_PATH` on Windows (os error 206) even for
    /// directories that can still be traversed through verbatim paths. A sole directory
    /// input like this must be expanded into absolute input paths, without changing
    /// the working directory.
    #[cfg(windows)]
    #[test]
    fn sole_directory_beyond_max_path_expands_into_absolute_inputs() {
        use std::os::windows::ffi::OsStrExt as _;

        let fixture = tempfile::tempdir().unwrap();
        let mut deep = fixture.path().join("用户目录".repeat(20));
        while deep.as_os_str().encode_wide().count() < 270 {
            deep = deep.join("a-long-directory-name-to-exceed-max-path");
        }
        let deep = PathBuf::from(format!(r"\\?\{}", deep.display()));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("file.txt"), b"x").unwrap();

        let cwd = std::env::current_dir().unwrap();
        let mut options = super::walk_options_from(&scan_args()).unwrap();
        let (paths, expanded_root) =
            super::extract_paths_maybe_set_cwd(vec![deep.clone()], &mut options).unwrap();

        // The directory could not be entered, so the working directory is unchanged.
        assert_eq!(std::env::current_dir().unwrap(), cwd);
        assert_eq!(expanded_root.as_deref(), Some(deep.as_path()));
        assert_eq!(paths, vec![deep.join("file.txt")]);
        // Traversals resolve ignore patterns against the expanded directory.
        assert_eq!(options.base_dir.as_deref(), Some(deep.as_path()));

        #[cfg(feature = "tui-crossplatform")]
        {
            let mut options = super::walk_options_from(&scan_args()).unwrap();
            let (paths, open_root) =
                super::interactive_input_paths(vec![deep.clone()], &mut options).unwrap();
            assert_eq!(paths, vec![deep.clone()]);
            assert!(open_root);
            assert_eq!(options.base_dir.as_deref(), Some(deep.as_path()));
            assert_eq!(std::env::current_dir().unwrap(), cwd);
        }

        let mut aggregate_options = super::walk_options_from(&scan_args()).unwrap();
        let super::AggregateInputs::Paths(aggregate_paths) =
            super::extract_aggregate_inputs_maybe_set_cwd(
                vec![deep.clone()],
                &mut aggregate_options,
            )
            .unwrap()
        else {
            panic!("aggregation must fall back to paths when the directory exceeds MAX_PATH");
        };
        assert_eq!(
            aggregate_paths, paths,
            "aggregation must use the same absolute inputs after error 206"
        );
        assert_eq!(
            std::env::current_dir().unwrap(),
            cwd,
            "aggregation's fallback must leave the working directory unchanged"
        );
        assert_eq!(
            aggregate_options.base_dir.as_deref(),
            Some(deep.as_path()),
            "aggregation must anchor ignore matching to the expanded root"
        );

        // Removing the deep tree only works through its verbatim path.
        fs::remove_dir_all(&deep).ok();
    }
}
