use std::fs;
use std::process::{Command, Output};

fn run_help(command: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pinget"))
        .args([command, "--help"])
        .output()
        .expect("run pinget help")
}

fn run_without_a_package_match(command: &str, mirror_arguments: &[&str]) -> Output {
    let app_root = std::env::temp_dir().join(format!("pinget-github-mirror-{}-{command}", std::process::id()));
    fs::create_dir_all(&app_root).expect("create isolated Pinget app root");

    let mut process = Command::new(env!("CARGO_BIN_EXE_pinget"));
    process
        .arg(command)
        .args(mirror_arguments)
        .env("PINGET_APPROOT", &app_root);
    if command == "upgrade" {
        process.args(["--all", "--source", "pinget-github-mirror-no-such-source"]);
    } else {
        process.args([
            "--id",
            "Pinget.GithubMirror.NoSuchPackage",
            "--exact",
            "--source",
            "pinget-github-mirror-no-such-source",
            "--accept-package-agreements",
        ]);
    }

    let output = process.output().expect("run pinget with a nonexistent package");
    fs::remove_dir_all(app_root).expect("remove isolated Pinget app root");
    output
}

fn assert_mirror_option_is_parsed(command: &str) {
    let help = run_help(command);
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help.status.success(), "`{command} --help` failed:\n{help_stdout}");
    assert!(
        help_stdout.contains("--github-mirror"),
        "`{command}` help does not expose --github-mirror:\n{help_stdout}"
    );

    for mirror_arguments in [
        &["--github-mirror=https://mirror.example"][..],
        &["--github-mirror", "https://mirror.example"][..],
    ] {
        let output = run_without_a_package_match(command, mirror_arguments);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}\n{stderr}");

        assert!(
            !combined.contains("unexpected argument '--github-mirror"),
            "`{command}` rejected the mirror option:\n{combined}"
        );
        let expected = if command == "upgrade" {
            assert!(output.status.success(), "`{command}` failed:\n{combined}");
            // The isolated app root has no Homebrew packages to upgrade off Windows.
            if cfg!(windows) {
                "No applicable upgrade found."
            } else {
                "Upgrading packages is not supported on this platform"
            }
        } else {
            "source 'pinget-github-mirror-no-such-source' was not configured"
        };
        assert!(
            combined.contains(expected),
            "`{command}` did not reach the expected command result `{expected}`:\n{combined}"
        );
    }
}

#[test]
fn download_parses_github_mirror_in_both_value_forms() {
    assert_mirror_option_is_parsed("download");
}

#[test]
fn install_parses_github_mirror_in_both_value_forms() {
    assert_mirror_option_is_parsed("install");
}

#[test]
fn upgrade_all_parses_github_mirror_in_both_value_forms() {
    assert_mirror_option_is_parsed("upgrade");
}
