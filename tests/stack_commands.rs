use std::{fs, process::Command};

#[test]
fn flamegraph_keeps_numeric_name_suffixes_out_of_sample_counts() {
    let fixture = tempfile::tempdir().unwrap();
    let input = fixture.path().join("input");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("Backup 2025"), b"ab").unwrap();
    fs::write(input.join("Backup 2026"), b"abcdef").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_dua"))
        .current_dir(fixture.path())
        .args(["flamegraph", "-A", "-o", "usage.svg", "input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let svg = fs::read_to_string(fixture.path().join("usage.svg")).unwrap();
    assert!(svg.contains("Backup 2025&quot; (2 bytes,"));
    assert!(svg.contains("Backup 2026&quot; (6 bytes,"));
}

#[test]
fn stacks_and_flamegraph_commands_use_the_folded_output() {
    let fixture = tempfile::tempdir().unwrap();
    let input = fixture.path().join("input");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("payload"), b"data").unwrap();

    let stacks = Command::new(env!("CARGO_BIN_EXE_dua"))
        .args(["stacks", input.to_str().unwrap()])
        .output()
        .unwrap();
    let legacy = Command::new(env!("CARGO_BIN_EXE_dua"))
        .args(["aggregate", "--stack", input.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(stacks.status.success());
    assert!(legacy.status.success());
    assert_eq!(stacks.stdout, legacy.stdout);

    let flamegraph = Command::new(env!("CARGO_BIN_EXE_dua"))
        .current_dir(fixture.path())
        .args([
            "flamegraph",
            "--output",
            "usage.svg",
            "--palette",
            "blue",
            "--width",
            "640",
            "--min-width",
            "0",
            "--title",
            "Fixture Disk Usage",
            "--inverted",
            "input",
        ])
        .output()
        .unwrap();
    assert!(flamegraph.status.success());
    assert_eq!(flamegraph.stdout, b"");
    let svg = fs::read_to_string(fixture.path().join("usage.svg")).unwrap();
    assert!(svg.contains("<svg"));
    assert!(svg.contains("width=\"640\""));
    assert!(svg.contains(">Fixture Disk Usage</text>"));
    assert!(svg.contains("bytes"));
    assert!(svg.contains("Path:"));
    assert!(svg.contains("payload"));
}
