use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const VARIABLES: [&str; 4] = [
    "DUA_FORMAT",
    "DUA_THREADS",
    "DUA_IGNORE_DIRS",
    "DUA_IGNORE_FROM",
];

fn dua(cwd: &Path, env: Option<(&str, &str)>, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dua"));
    for variable in VARIABLES {
        command.env_remove(variable);
    }
    let output = command
        .envs(env)
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().to_owned();
    for (directory, size) in [("one", 10_000), ("two", 30_000)] {
        let directory = root.join("input").join(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("payload"), vec![0; size]).unwrap();
    }
    fs::write(root.join("exclude-one"), "/one\n").unwrap();
    fs::write(root.join("exclude-two"), "/two\n").unwrap();
    (fixture, root)
}

#[test]
fn typed_options_override_the_environment_before_and_after_a_subcommand() {
    let (_fixture, root) = fixture();
    let input = root.join("input");

    for (variable, value, option, typed) in [
        // Not a default on any platform.
        ("DUA_FORMAT", "mib", "--format", "bytes"),
        ("DUA_IGNORE_DIRS", "two", "--ignore-dirs", "one"),
        (
            "DUA_IGNORE_FROM",
            "../exclude-two",
            "--ignore-from",
            "../exclude-one",
        ),
    ] {
        let env = Some((variable, value));
        let option = [option, typed];
        let aggregate = ["aggregate", "--apparent-size", "."];

        assert_ne!(
            dua(&input, env, &aggregate),
            dua(&input, None, &aggregate),
            "{variable} applies if the option is not typed"
        );
        for args in [
            [&option[..], &aggregate].concat(),
            [&aggregate[..], &option].concat(),
        ] {
            assert_eq!(
                dua(&input, env, &args),
                dua(&input, None, &args),
                "{variable} does not affect {args:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    {
        let defaults = ["-i", "/proc", "-i", "/dev", "-i", "/sys", "-i", "/run"];
        let args = [&defaults[..], &["aggregate", "-i", "two", "."]].concat();
        assert_eq!(
            dua(&input, None, &args),
            dua(&input, None, &["aggregate", "."])
        );
    }

    let stacks = ["stacks", "--ignore-dirs", "one", "."];
    assert_eq!(
        dua(&input, Some(("DUA_IGNORE_DIRS", "two")), &stacks),
        dua(&input, None, &stacks),
        "commands without --format follow the same rule"
    );
}

#[test]
fn typed_threads_override_the_environment_before_and_after_a_subcommand() {
    let (_fixture, root) = fixture();
    // The thread count doesn't affect the output, so look at the options in the log.
    for (index, (args, expected)) in [
        (&["aggregate", "input"][..], true),
        (&["aggregate", "--threads", "2", "input"], false),
        (&["--threads", "2", "aggregate", "input"], false),
        (&["--threads", "0", "aggregate", "input"], false),
        (&["--threads", "0", "aggregate", "-t", "3", "input"], false),
    ]
    .into_iter()
    .enumerate()
    {
        let log = format!("{index}.log");
        let args = [&["--log-file", &log][..], args].concat();
        dua(&root, Some(("DUA_THREADS", "3")), &args);
        let log = fs::read_to_string(root.join(&log)).unwrap();
        assert_eq!(log.contains("threads: 3,"), expected, "{args:?}\n{log}");
    }
}
