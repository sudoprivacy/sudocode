//! `scode a2a setup` and `scode a2a update` hand the work to the bridge package
//! and never start a session, whatever is typed after `a2a`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("scode-a2a-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).expect("temp home");
    let home = home.canonicalize().expect("canonical temp home");
    // On Windows `canonicalize` adds the `\\?\` prefix, and node cannot start a
    // script named that way; the plain spelling is the same folder.
    match home.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
        Some(plain) => PathBuf::from(plain),
        None => home,
    }
}

fn scode(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scode"));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home);
    command
}

fn node() -> Option<PathBuf> {
    let name = if cfg!(windows) { "node.exe" } else { "node" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// A stand-in bridge package: it passes or fails its integrity check on
/// request, and otherwise reports the arguments it was started with.
fn fixture_package(home: &Path, verifies: bool) -> PathBuf {
    let package = home.join("package");
    fs::create_dir_all(package.join("dist")).expect("package folder");
    fs::write(
        package.join("dist").join("server.cjs"),
        format!(
            r"const fs = require('node:fs'), path = require('node:path');
const args = process.argv.slice(2);
if (args[0] === '--verify') {{
  if ({verifies}) {{ console.log(JSON.stringify({{ verified: true }})); process.exit(0); }}
  console.error('Package integrity mismatch: dist/server.cjs'); process.exit(1);
}}
fs.writeFileSync(path.join(__dirname, 'setup-ran'), '');
const ok = args.includes('--issuer') || args[0] === '--update-attachments';
console.log(JSON.stringify({{ ok, argv: args }}));
process.exit(ok ? 0 : 1);
"
        ),
    )
    .expect("fixture entry");
    package
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is one JSON object ({error}): {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn anything_after_a2a_that_is_not_a_command_is_refused_without_a_session() {
    let home = temp_home("usage");
    for args in [
        vec!["a2a"],
        vec!["a2a", "setup"],
        vec!["a2a", "setup", "emacs"],
        vec!["a2a", "what", "is", "this"],
    ] {
        let output = scode(&home).args(&args).output().expect("scode runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} must not succeed");
        assert!(
            output.stdout.is_empty(),
            "{args:?} printed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains("Usage") || stderr.contains("usage"),
            "{args:?} shows how to use the command: {stderr}"
        );
    }
    // No session, so no session store was created in the working folder.
    assert!(!home.join(".scode").exists());
    let help = scode(&home)
        .args(["a2a", "setup", "--help"])
        .output()
        .expect("scode runs");
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("--issuer") && text.contains("claude"),
        "{text}"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn a_node_that_cannot_run_is_reported_with_the_flag_to_fix_it() {
    let home = temp_home("node");
    let output = scode(&home)
        .args(["a2a", "setup", "claude", "--node"])
        .arg(home.join("no-such-node"))
        .output()
        .expect("scode runs");
    assert_eq!(output.status.code(), Some(1));
    let report = json(&output);
    assert_eq!(report["ok"], false);
    assert_eq!(report["state"], "needs_input");
    assert_eq!(report["changedAnything"], false);
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("is not Node.js 20 or newer"),
        "{report}"
    );
    let next = report["next"][0]["argv"]
        .as_array()
        .expect("an exact next command");
    assert_eq!(next[1..4], ["a2a", "setup", "claude"]);
    assert_eq!(next[next.len() - 2], "--node");
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn setup_hands_over_to_the_package_with_what_the_caller_typed() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("handover");
    let package = fixture_package(&home, true);
    let run = |extra: &[&str]| {
        scode(&home)
            // Only node is on PATH, so no other scode can be found.
            .env("PATH", node.parent().expect("node has a folder"))
            .args(["a2a", "setup", "claude", "--sdk"])
            .arg(&package)
            .args(extra)
            .output()
            .expect("scode runs")
    };

    let output = run(&["--issuer", "https://founder.example:2126"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json(&output);
    let argv: Vec<&str> = report["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(
        argv[..3],
        ["--setup-claude", "--issuer", "https://founder.example:2126"]
    );
    let scode_flag = argv
        .iter()
        .position(|arg| *arg == "--scode")
        .expect("this scode is named when no other is installed");
    assert_eq!(
        Path::new(argv[scode_flag + 1]).file_name(),
        Path::new(env!("CARGO_BIN_EXE_scode")).file_name()
    );
    let caller: Vec<String> = serde_json::from_str(
        argv[argv.iter().position(|arg| *arg == "--caller-argv").unwrap() + 1],
    )
    .unwrap();
    assert_eq!(caller[1..4], ["a2a", "setup", "claude"]);
    assert!(
        caller.contains(&"--issuer".to_string()),
        "the caller's own flags are repeated: {caller:?}"
    );

    // The package's verdict is the command's exit code.
    assert_eq!(run(&[]).status.code(), Some(1));
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn codex_goes_to_its_own_setup_and_misplaced_options_are_refused() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("codex");
    let package = fixture_package(&home, true);

    // Codex goes to the package's Codex setup, with its own options.
    let codex = scode(&home)
        .env("PATH", node.parent().expect("node has a folder"))
        .args([
            "a2a",
            "setup",
            "codex",
            "--issuer",
            "https://founder.example:2126",
        ])
        .args(["--approve-tools", "--port", "24000", "--sdk"])
        .arg(&package)
        .output()
        .expect("scode runs");
    assert_eq!(
        codex.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&codex.stderr)
    );
    let report = json(&codex);
    let argv: Vec<&str> = report["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(argv[0], "--setup-codex");
    assert!(
        argv.windows(2).any(|pair| pair == ["--port", "24000"]),
        "{argv:?}"
    );
    assert!(argv.contains(&"--approve-tools"), "{argv:?}");

    // An option for the other program is refused by name, before anything runs.
    fs::remove_file(package.join("dist").join("setup-ran")).expect("the fixture ran above");
    let misplaced = scode(&home)
        .env("PATH", node.parent().expect("node has a folder"))
        .args(["a2a", "setup", "claude", "--approve-tools", "--sdk"])
        .arg(&package)
        .output()
        .expect("scode runs");
    assert_eq!(misplaced.status.code(), Some(1));
    let report = json(&misplaced);
    assert_eq!(report["state"], "needs_input");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("--approve-tools does not apply to `setup claude`"),
        "{report}"
    );
    assert!(!package.join("dist").join("setup-ran").exists());
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn a_package_that_fails_its_integrity_check_sets_nothing_up() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("integrity");
    let package = fixture_package(&home, false);
    let output = scode(&home)
        .env("PATH", node.parent().expect("node has a folder"))
        .args([
            "a2a",
            "setup",
            "claude",
            "--issuer",
            "https://founder.example:2126",
            "--sdk",
        ])
        .arg(&package)
        .output()
        .expect("scode runs");
    assert_eq!(output.status.code(), Some(1));
    let report = json(&output);
    assert_eq!(report["state"], "failed");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("Package integrity mismatch"),
        "{report}"
    );
    assert!(
        !package.join("dist").join("setup-ran").exists(),
        "setup must not run on a package that fails its check"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

/// Setup's default folder in `home`, as an earlier `scode a2a setup` leaves it.
fn attached(home: &Path) -> PathBuf {
    let root = home
        .join(".config")
        .join("sudocode")
        .join("acp")
        .join("a2a");
    fs::create_dir_all(&root).expect("config root");
    root
}

#[test]
fn an_update_with_nothing_attached_is_silent_and_needs_no_node() {
    let home = temp_home("update-clean");
    let elsewhere = home.join("no such root");
    for args in [
        vec!["a2a".into(), "update".into()],
        vec![
            "a2a".into(),
            "update".into(),
            "--config-root".into(),
            elsewhere.to_string_lossy().into_owned(),
        ],
    ] {
        // No Node.js anywhere on PATH: the command must not look for it.
        let output = scode(&home)
            .env("PATH", &home)
            .args(&args)
            .output()
            .expect("scode runs");
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "{args:?} printed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        !home.join(".config").exists() && !home.join(".local").exists(),
        "nothing is created on a machine that never attached anything"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn an_update_hands_over_to_the_package_naming_this_scode() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("update-handover");
    attached(&home);
    let package = fixture_package(&home, true);
    let output = scode(&home)
        .env("PATH", node.parent().expect("node has a folder"))
        .args([
            "a2a",
            "update",
            "--codex-command",
            "/opt/codex/bin/codex",
            "--sdk",
        ])
        .arg(&package)
        .output()
        .expect("scode runs");
    let report = json(&output);
    assert_eq!(output.status.code(), Some(0), "{report}");
    let argv: Vec<&str> = report["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|value| value.as_str().expect("a string"))
        .collect();
    assert_eq!(argv[0], "--update-attachments", "{argv:?}");
    let value = |flag: &str| {
        let at = argv.iter().position(|word| *word == flag);
        at.map(|at| argv[at + 1])
    };
    assert_eq!(value("--codex-command"), Some("/opt/codex/bin/codex"));
    assert_eq!(
        value("--config-root"),
        None,
        "the default root is the package's to choose"
    );
    // The package moves an attachment only when its agents run this scode.
    assert_eq!(
        Path::new(value("--scode").expect("this scode is named"))
            .canonicalize()
            .expect("it exists"),
        Path::new(env!("CARGO_BIN_EXE_scode"))
            .canonicalize()
            .expect("the test binary")
    );
    let caller: Vec<String> =
        serde_json::from_str(value("--caller-argv").expect("what was typed")).expect("a list");
    assert_eq!(
        caller[1..4],
        ["a2a", "update", "--codex-command"],
        "{caller:?}"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn an_update_that_cannot_start_the_package_says_so_in_the_update_shape() {
    let home = temp_home("update-no-node");
    let root = home.join("chosen root");
    fs::create_dir_all(&root).expect("config root");
    let output = scode(&home)
        .env("PATH", &home)
        .args(["a2a", "update", "--config-root"])
        .arg(&root)
        .output()
        .expect("scode runs");
    assert_eq!(output.status.code(), Some(1));
    let report = json(&output);
    assert_eq!(report["ok"], false);
    assert_eq!(report["state"], "needs_action");
    assert_eq!(report["frontends"], serde_json::json!([]));
    assert_eq!(report["error"], "Node.js was not found");
    let next: Vec<&str> = report["next"][0]["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|value| value.as_str().expect("a string"))
        .collect();
    assert_eq!(
        next[next.len() - 2..],
        ["--node", "/ABSOLUTE/PATH/node"],
        "{next:?}"
    );
    assert_eq!(next[1..3], ["a2a", "update"], "{next:?}");
    fs::remove_dir_all(home).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn an_update_started_as_another_user_moves_nothing() {
    use std::os::unix::fs::MetadataExt;
    let home = temp_home("update-other-user");
    // A folder of another user: the system's root folder, unless the tests run as its owner.
    let foreign = Path::new("/");
    if fs::metadata(foreign).expect("/").uid() == fs::metadata(&home).expect("home").uid() {
        eprintln!("skipped: the tests run as the owner of /");
        fs::remove_dir_all(home).expect("cleanup");
        return;
    }
    // No Node.js on PATH: the refusal comes before anything is started.
    let output = scode(&home)
        .env("PATH", &home)
        .args(["a2a", "update", "--config-root"])
        .arg(foreign)
        .output()
        .expect("scode runs");
    assert_eq!(output.status.code(), Some(1));
    let report = json(&output);
    assert_eq!(report["state"], "needs_action");
    assert_eq!(report["error"], "/ belongs to another user");
    assert!(
        report["instructions"][1]
            .as_str()
            .expect("what to do")
            .contains("without sudo"),
        "{report}"
    );
    let next: Vec<&str> = report["next"][0]["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .map(|value| value.as_str().expect("a string"))
        .collect();
    assert_eq!(
        next[1..],
        ["a2a", "update", "--config-root", "/"],
        "{next:?}"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

/// A stand-in bridge package that passes its integrity check and ends an
/// update with `report` on its output and `code`.
fn reporting_package(home: &Path, report: &str, code: i32) -> PathBuf {
    let package = home.join("package");
    fs::create_dir_all(package.join("dist")).expect("package folder");
    fs::write(package.join("dist").join("report"), report).expect("fixture report");
    fs::write(
        package.join("dist").join("server.cjs"),
        format!(
            r"const fs = require('node:fs'), path = require('node:path');
if (process.argv[2] === '--verify') {{ console.log(JSON.stringify({{ verified: true }})); process.exit(0); }}
process.stdout.write(fs.readFileSync(path.join(__dirname, 'report')));
process.exit({code});
"
        ),
    )
    .expect("fixture entry");
    package
}

/// `scode a2a update --plain` against a package that ends with `report` and `code`.
fn plain_update(home: &Path, node: &Path, report: &str, code: i32) -> (Output, PathBuf) {
    attached(home);
    let package = reporting_package(home, report, code);
    let output = scode(home)
        .env("PATH", node.parent().expect("node has a folder"))
        .args(["a2a", "update", "--plain", "--sdk"])
        .arg(&package)
        .output()
        .expect("scode runs");
    (output, package)
}

#[test]
fn a_person_is_told_an_update_in_plain_lines() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("update-plain");
    let (moved, _) = plain_update(
        &home,
        &node,
        r#"{"ok":true,"state":"moved","frontends":[],"next":[],
            "instructions":["Claude Code: Start a new Claude Code session."]}"#,
        0,
    );
    assert_eq!(moved.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&moved.stdout).replace("\r\n", "\n"),
        "agent network attachments: moved to this version's bridge\n  Claude Code: Start a new Claude Code session.\n"
    );

    let (waiting, _) = plain_update(
        &home,
        &node,
        r#"{"ok":false,"state":"needs_action","frontends":[],
            "instructions":["Codex: Still loaded: codex-a (/work/a)."],
            "next":[{"why":"Run again once the old bridge has stopped","argv":["scode","a2a","update","--plain"]}]}"#,
        1,
    );
    assert_eq!(
        waiting.status.code(),
        Some(1),
        "the package's exit code stays this command's"
    );
    assert_eq!(
        String::from_utf8_lossy(&waiting.stdout).replace("\r\n", "\n"),
        "agent network attachments: action needed\n  Codex: Still loaded: codex-a (/work/a).\n  Run again once the old bridge has stopped: scode a2a update --plain\n"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn an_update_in_order_tells_a_person_nothing() {
    let home = temp_home("update-plain-in-order");
    // Nothing attached: no Node.js is looked for, as without the flag.
    let clean = scode(&home)
        .env("PATH", &home)
        .args(["a2a", "update", "--plain"])
        .output()
        .expect("scode runs");
    assert_eq!(clean.status.code(), Some(0));
    assert!(clean.stdout.is_empty() && clean.stderr.is_empty());

    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        fs::remove_dir_all(home).expect("cleanup");
        return;
    };
    let (current, _) = plain_update(
        &home,
        &node,
        r#"{"ok":true,"state":"up_to_date","frontends":[],"instructions":["Nothing to move."],"next":[]}"#,
        0,
    );
    assert_eq!(current.status.code(), Some(0));
    assert!(
        current.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&current.stdout)
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn a_failure_without_a_result_is_still_told_to_a_person() {
    let Some(node) = node() else {
        eprintln!("skipped: no node on PATH");
        return;
    };
    let home = temp_home("update-plain-broken");
    let (broken, _) = plain_update(&home, &node, "TypeError: boom", 3);
    assert_eq!(broken.status.code(), Some(3));
    let told = String::from_utf8_lossy(&broken.stdout).replace("\r\n", "\n");
    let lines: Vec<&str> = told.lines().collect();
    assert_eq!(
        lines[0], "agent network attachments: result unknown",
        "{told}"
    );
    assert!(
        lines.len() == 2
            && lines[1].starts_with(
                "  The update ended without a readable result (exit 3). For its report: "
            )
            && lines[1].contains(" a2a update --sdk "),
        "{told}"
    );
    assert!(
        !told.contains("--plain") && !told.contains("boom"),
        "the command it names prints the report: {told}"
    );
    fs::remove_dir_all(home).expect("cleanup");
}

#[test]
fn a_refusal_before_the_package_starts_is_told_in_plain_lines() {
    let home = temp_home("update-plain-no-node");
    let root = home.join("chosen");
    fs::create_dir_all(&root).expect("config root");
    let output = scode(&home)
        .env("PATH", &home)
        .args(["a2a", "update", "--plain", "--config-root"])
        .arg(&root)
        .output()
        .expect("scode runs");
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let lines: Vec<&str> = told.lines().collect();
    assert_eq!(
        lines[0], "agent network attachments: action needed",
        "{told}"
    );
    assert!(
        lines.len() > 2 && lines[1..].iter().all(|line| line.starts_with("  ")),
        "what to do follows, indented: {told}"
    );
    let next = lines[lines.len() - 1];
    assert!(
        next.contains(" a2a update --plain --config-root ")
            && next.ends_with("--node /ABSOLUTE/PATH/node"),
        "{told}"
    );
    fs::remove_dir_all(home).expect("cleanup");
}
