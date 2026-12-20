//! `scode a2a setup <frontend>`: attach Claude Code or Codex to the agent network.
//! `scode a2a update`: move what setup attached to this scode's bridge package.
//!
//! The logic lives in the bridge package (`sdk/typescript`), which is also
//! what the frontend runs afterwards. A release build of scode carries that
//! package, so these commands need nothing else transferred to the machine
//! and the two versions always match. They start no session and call no model.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::json;

// `BUNDLED_SDK: &[(&str, &[u8])]`, written by build.rs: the bridge package's
// files when the build was given `SCODE_A2A_SDK_DIR`, otherwise empty.
include!(concat!(env!("OUT_DIR"), "/a2a_sdk.rs"));

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum A2aFrontend {
    /// Claude Code
    Claude,
    /// Codex (macOS and Linux)
    Codex,
}

impl A2aFrontend {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct A2aSetupArgs {
    /// The program to attach
    #[arg(value_enum)]
    pub(crate) frontend: A2aFrontend,
    /// The node that issues agent names, as https://HOST:PORT. Needed once per machine
    #[arg(long, value_name = "URL")]
    pub(crate) issuer: Option<String>,
    /// Data folder of the Nexus node on this machine (default: from ~/.nexus/run/node.json)
    #[arg(long, value_name = "DIR")]
    pub(crate) node_data_dir: Option<PathBuf>,
    /// The nexus-agent-enroll executable (default: PATH, then ~/.local/share/nexus/operator)
    #[arg(long, value_name = "FILE")]
    pub(crate) nexus_enroll: Option<PathBuf>,
    /// The scode each attached agent runs (default: ~/.nexus/bin/scode, then PATH, then this one)
    #[arg(long, value_name = "FILE")]
    pub(crate) scode: Option<PathBuf>,
    /// The claude executable (default: PATH). Only for `setup claude`
    #[arg(long, value_name = "FILE")]
    pub(crate) claude_command: Option<PathBuf>,
    /// The real codex executable, not a launcher (default: PATH). Only for `setup codex`
    #[arg(long, value_name = "FILE")]
    pub(crate) codex_command: Option<PathBuf>,
    /// Let Codex call the bridge's four tools without asking, so a message can
    /// wake an idle session. Only for `setup codex`
    #[arg(long)]
    pub(crate) approve_tools: bool,
    /// Write a codex launcher at this path, for people who start Codex with
    /// `-c approvals_reviewer=user`. Only for `setup codex`
    #[arg(long, value_name = "FILE")]
    pub(crate) command_entry: Option<PathBuf>,
    /// Local port of the Codex bridge (default 23262). Only for `setup codex`
    #[arg(long, value_name = "PORT")]
    pub(crate) port: Option<u16>,
    /// Where setup keeps its files (default: ~/.config/sudocode/acp/a2a)
    #[arg(long, value_name = "DIR")]
    pub(crate) config_root: Option<PathBuf>,
    /// The Node.js executable, version 20 or newer (default: PATH)
    #[arg(long, value_name = "FILE")]
    pub(crate) node: Option<PathBuf>,
    /// Use this bridge package folder instead of the one built into scode
    #[arg(long, value_name = "DIR")]
    pub(crate) sdk: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct A2aUpdateArgs {
    /// Where setup keeps its files (default: ~/.config/sudocode/acp/a2a)
    #[arg(long, value_name = "DIR")]
    pub(crate) config_root: Option<PathBuf>,
    /// The claude executable (default: PATH)
    #[arg(long, value_name = "FILE")]
    pub(crate) claude_command: Option<PathBuf>,
    /// The real codex executable, not a launcher (default: PATH, then the one
    /// the attachment already uses)
    #[arg(long, value_name = "FILE")]
    pub(crate) codex_command: Option<PathBuf>,
    /// The Node.js executable, version 20 or newer (default: PATH)
    #[arg(long, value_name = "FILE")]
    pub(crate) node: Option<PathBuf>,
    /// Use this bridge package folder instead of the one built into scode
    #[arg(long, value_name = "DIR")]
    pub(crate) sdk: Option<PathBuf>,
    /// For a person: print a few plain lines instead of the JSON object, and
    /// nothing when all is in order
    #[arg(long)]
    pub(crate) plain: bool,
}

/// Why a command stopped before the bridge package could take over, in the
/// same shape the package itself reports, so a caller reads one format.
struct Stop {
    state: &'static str,
    error: String,
    instructions: Vec<String>,
    next: Vec<(String, Vec<String>)>,
}

impl Stop {
    fn next(&self) -> Vec<serde_json::Value> {
        self.next
            .iter()
            .map(|(why, argv)| json!({ "why": why, "argv": argv }))
            .collect()
    }

    /// As the result of setting up one frontend.
    fn print(&self, frontend: A2aFrontend) {
        print_report(&json!({
            "ok": false,
            "frontend": frontend.name(),
            "state": self.state,
            "changed": [],
            "verified": [],
            "notVerified": [],
            "instructions": self.instructions,
            "next": self.next(),
            "changedAnything": false,
            "error": self.error,
        }));
    }

    /// As the result of an update, which names no single frontend: the report
    /// for a program, or for a person the lines `scode update` shows.
    fn tell_update(&self, plain: bool) {
        let report = json!({
            "ok": false,
            "state": "needs_action",
            "frontends": [],
            "instructions": self.instructions,
            "next": self.next(),
            "error": self.error,
        });
        if !plain {
            print_report(&report);
        } else if let Some(summary) = update_summary(report.to_string().as_bytes()) {
            println!("{summary}");
        }
    }
}

fn print_report(report: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(report).expect("a JSON value serializes")
    );
}

fn text(path: Option<&PathBuf>) -> Option<String> {
    path.map(|path| path.to_string_lossy().into_owned())
}

/// Where setup keeps its files unless told otherwise. The bridge package
/// decides this (`setupConfigRoot`); a test holds the two together.
const DEFAULT_CONFIG_ROOT: [&str; 4] = [".config", "sudocode", "acp", "a2a"];

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn on_path(name: &str) -> Option<PathBuf> {
    let names: &[String] = &if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|directory| directory.is_absolute())
        .flat_map(|directory| names.iter().map(move |name| directory.join(name)))
        .find(|candidate| candidate.is_file())
}

/// The major version `node --version` reports, as in `v22.21.0`.
fn node_major(node: &Path) -> Option<u32> {
    let output = Command::new(node).arg("--version").output().ok()?;
    String::from_utf8(output.stdout)
        .ok()?
        .trim()
        .strip_prefix('v')?
        .split('.')
        .next()?
        .parse()
        .ok()
}

fn find_node(named: Option<&PathBuf>, typed: &[String]) -> Result<PathBuf, Stop> {
    let retry = |extra: &[&str]| {
        typed
            .iter()
            .cloned()
            .chain(extra.iter().map(ToString::to_string))
            .collect::<Vec<_>>()
    };
    let Some(node) = named.cloned().or_else(|| on_path("node")) else {
        return Err(Stop {
            state: "needs_input",
            error: "Node.js was not found".into(),
            instructions: vec![
                "The bridge is a Node.js program, and `node` is not on PATH.".into(),
                "Install Node.js 20 or newer, or pass the absolute path of an existing one with --node.".into(),
            ],
            next: vec![(
                "Run again naming the Node.js executable".into(),
                retry(&["--node", "/ABSOLUTE/PATH/node"]),
            )],
        });
    };
    match node_major(&node) {
        Some(major) if major >= 20 => Ok(node),
        found => Err(Stop {
            state: "needs_input",
            error: format!(
                "{} is not Node.js 20 or newer{}",
                node.display(),
                found.map_or_else(String::new, |major| format!(" (it is version {major})"))
            ),
            instructions: vec![
                "The bridge needs Node.js 20 or newer.".into(),
                "Install a newer Node.js, or pass the absolute path of one with --node.".into(),
            ],
            next: vec![(
                "Run again naming a newer Node.js".into(),
                retry(&["--node", "/ABSOLUTE/PATH/node"]),
            )],
        }),
    }
}

fn package_commit(files: &[(&str, &[u8])]) -> Option<String> {
    let (_, manifest) = files.iter().find(|(name, _)| *name == "manifest.json")?;
    let manifest: serde_json::Value = serde_json::from_slice(manifest).ok()?;
    let commit = manifest.get("sourceCommit")?.as_str()?;
    (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| commit.to_string())
}

/// Write the package `files` to its versioned folder under `versions`, once.
///
/// The layout is the one `npm install --prefix <folder>` of the same archive
/// produces, so either way of installing a version yields the same paths.
fn unpack(versions: &Path, files: &[(&str, &[u8])]) -> Result<PathBuf, String> {
    let commit = package_commit(files).ok_or("the bridge package names no source commit")?;
    let version = versions.join(&commit);
    let package = version.join("node_modules").join("@sudocode").join("acp");
    if package.join("manifest.json").is_file() {
        return Ok(package);
    }
    if version.exists() {
        return Err(format!(
            "{} exists but holds no complete bridge package; remove that folder and run again",
            version.display()
        ));
    }
    fs::create_dir_all(versions).map_err(|e| format!("create {}: {e}", versions.display()))?;
    let staging = versions.join(format!(".unpack-{commit}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    let staged = staging.join("node_modules").join("@sudocode").join("acp");
    let written = files.iter().try_for_each(|(name, bytes)| {
        let file = staged.join(name);
        fs::create_dir_all(file.parent().expect("a package file has a parent"))
            .and_then(|()| fs::write(&file, bytes))
            .map_err(|e| format!("write {}: {e}", file.display()))
    });
    // Rename as the last step: a version folder is either absent or complete.
    let installed = written.and_then(|()| {
        fs::rename(&staging, &version).or_else(|e| {
            // Another run finished the same version first.
            if package.join("manifest.json").is_file() {
                Ok(())
            } else {
                Err(format!("install {}: {e}", version.display()))
            }
        })
    });
    let _ = fs::remove_dir_all(&staging);
    installed.map(|()| package)
}

fn bridge_entry(sdk: Option<&PathBuf>, typed: &[String]) -> Result<PathBuf, Stop> {
    let package = if let Some(sdk) = sdk {
        sdk.clone()
    } else if BUNDLED_SDK.is_empty() {
        return Err(Stop {
            state: "needs_input",
            error: "this scode build carries no bridge package".into(),
            instructions: vec![
                "Release builds of scode include the bridge package; this build was made without it.".into(),
                "Install the package (`@sudocode/acp`) into its own folder and pass that folder with --sdk, or use a release build of scode.".into(),
            ],
            next: vec![(
                "Run again naming the bridge package folder".into(),
                typed
                    .iter()
                    .cloned()
                    .chain(["--sdk".to_string(), "/ABSOLUTE/PATH/node_modules/@sudocode/acp".to_string()])
                    .collect(),
            )],
        });
    } else {
        let fail = |error: String| Stop {
            state: "failed",
            error,
            instructions: vec![
                "The bridge package built into scode could not be written to this user's folder."
                    .into(),
                "Fix the cause named in \"error\", then run the same command again.".into(),
            ],
            next: Vec::new(),
        };
        let home =
            home().ok_or_else(|| fail("no home folder is set (HOME or USERPROFILE)".into()))?;
        let versions = home
            .join(".local")
            .join("share")
            .join("sudocode")
            .join("acp")
            .join("versions");
        unpack(&versions, BUNDLED_SDK).map_err(fail)?
    };
    let entry = package.join("dist").join("server.cjs");
    if entry.is_file() && entry.is_absolute() {
        Ok(entry)
    } else {
        Err(Stop {
            state: "needs_input",
            error: format!("{} is not a bridge package", package.display()),
            instructions: vec![
                "--sdk must be the absolute folder of an installed `@sudocode/acp` package: the one that contains dist/server.cjs.".into(),
            ],
            next: Vec::new(),
        })
    }
}

/// Run setup for `args`; the returned value is the process exit code.
pub(crate) fn run_setup(args: &A2aSetupArgs, typed: &[String]) -> i32 {
    // An option for the other program is named, instead of being dropped.
    let misplaced: &[(&str, bool)] = match args.frontend {
        A2aFrontend::Claude => &[
            ("--codex-command", args.codex_command.is_some()),
            ("--approve-tools", args.approve_tools),
            ("--command-entry", args.command_entry.is_some()),
            ("--port", args.port.is_some()),
        ],
        A2aFrontend::Codex => &[("--claude-command", args.claude_command.is_some())],
    };
    if let Some((flag, _)) = misplaced.iter().find(|(_, given)| *given) {
        Stop {
            state: "needs_input",
            error: format!("{flag} does not apply to `setup {}`", args.frontend.name()),
            instructions: vec![format!(
                "Remove {flag} and run the command again; nothing was set up."
            )],
            next: Vec::new(),
        }
        .print(args.frontend);
        return 1;
    }
    let (node, entry) = match verified_bridge(args.node.as_ref(), args.sdk.as_ref(), typed) {
        Ok(found) => found,
        Err(stop) => {
            stop.print(args.frontend);
            return 1;
        }
    };

    let mut forwarded: Vec<String> = vec![format!("--setup-{}", args.frontend.name())];
    let mut pass = |flag: &str, value: Option<String>| {
        if let Some(value) = value {
            forwarded.extend([flag.to_string(), value]);
        }
    };
    pass("--issuer", args.issuer.clone());
    pass("--node-data-dir", text(args.node_data_dir.as_ref()));
    pass("--nexus-enroll", text(args.nexus_enroll.as_ref()));
    pass("--claude-command", text(args.claude_command.as_ref()));
    pass("--codex-command", text(args.codex_command.as_ref()));
    pass("--command-entry", text(args.command_entry.as_ref()));
    pass("--port", args.port.map(|port| port.to_string()));
    pass("--config-root", text(args.config_root.as_ref()));
    // The package looks for scode in the usual places. Only when it would find
    // none is this executable named, so a shared entry that gets repointed
    // stays the one the agents follow.
    let usual = home().is_some_and(|home| {
        home.join(".nexus")
            .join("bin")
            .join(if cfg!(windows) { "scode.exe" } else { "scode" })
            .exists()
    }) || on_path("scode").is_some();
    pass(
        "--scode",
        text(args.scode.as_ref()).or_else(|| {
            (!usual)
                .then(|| {
                    std::env::current_exe()
                        .ok()
                        .map(|exe| exe.to_string_lossy().into_owned())
                })
                .flatten()
        }),
    );
    // What the user typed, so the package's "next" commands are ones they can run.
    pass(
        "--caller-argv",
        Some(serde_json::to_string(typed).expect("strings serialize")),
    );
    if args.approve_tools {
        forwarded.push("--approve-tools".to_string());
    }
    hand_over(&node, &entry, &forwarded).unwrap_or_else(|stop| {
        stop.print(args.frontend);
        1
    })
}

/// Node.js and the bridge entry it will run, checked against the package's manifest.
fn verified_bridge(
    node: Option<&PathBuf>,
    sdk: Option<&PathBuf>,
    typed: &[String],
) -> Result<(PathBuf, PathBuf), Stop> {
    let node = find_node(node, typed)?;
    let entry = bridge_entry(sdk, typed)?;
    // A copied or truncated package is refused before it registers anything.
    let verified = Command::new(&node).arg(&entry).arg("--verify").output();
    if verified
        .as_ref()
        .is_ok_and(|output| output.status.success())
    {
        return Ok((node, entry));
    }
    Err(Stop {
        state: "failed",
        error: format!(
            "the bridge package at {} failed its integrity check: {}",
            entry.display(),
            verified.map_or_else(|e| e.to_string(), |o| String::from_utf8_lossy(&o.stderr).trim().to_string())
        ),
        instructions: vec![
            "The bridge package's files do not match its manifest, so nothing was changed.".into(),
            "Remove the package's version folder and run the same command again; scode writes a fresh copy.".into(),
        ],
        next: Vec::new(),
    })
}

/// Let the package do the work; its exit code is this command's.
fn hand_over(node: &Path, entry: &Path, forwarded: &[String]) -> Result<i32, Stop> {
    match Command::new(node).arg(entry).args(forwarded).status() {
        Ok(status) => Ok(status.code().unwrap_or(1)),
        Err(error) => Err(could_not_start(node, &error)),
    }
}

fn could_not_start(node: &Path, error: &std::io::Error) -> Stop {
    Stop {
        state: "failed",
        error: format!("could not start {}: {error}", node.display()),
        instructions: vec!["Node.js could not be started; nothing was changed.".into()],
        next: Vec::new(),
    }
}

/// The owner of `root` when that is not the user this command runs as.
#[cfg(unix)]
fn other_owner(root: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let owner = fs::metadata(root).ok()?.uid();
    (owner != nix::unistd::geteuid().as_raw()).then_some(owner)
}

#[cfg(not(unix))]
fn other_owner(_root: &Path) -> Option<u32> {
    None
}

/// Move what setup attached to this scode's bridge package; the returned value
/// is the process exit code.
pub(crate) fn run_update(args: &A2aUpdateArgs, typed: &[String]) -> i32 {
    // Most machines that run scode never attached anything. There is nothing
    // to move then, and no reason to need Node.js or to say anything.
    let root = args.config_root.clone().or_else(|| {
        home().map(|home| {
            DEFAULT_CONFIG_ROOT
                .iter()
                .fold(home, |path, part| path.join(part))
        })
    });
    let Some(root) = root.filter(|root| root.is_dir()) else {
        return 0;
    };
    // `sudo scode update` keeps the caller's home on some systems. Moving their
    // attachments as root would leave files they can no longer write.
    if let Some(owner) = other_owner(&root) {
        Stop {
            state: "refused",
            error: format!("{} belongs to another user", root.display()),
            instructions: vec![
                format!(
                    "{} belongs to user {owner}, and this command was started as another user, for example through sudo. Nothing was moved.",
                    root.display()
                ),
                "Run it again as the user who owns the attachments, without sudo.".into(),
            ],
            next: vec![(
                "Run again as the user who owns the attachments".into(),
                typed.to_vec(),
            )],
        }
        .tell_update(args.plain);
        return 1;
    }
    let handed =
        verified_bridge(args.node.as_ref(), args.sdk.as_ref(), typed).and_then(|(node, entry)| {
            let mut forwarded = vec!["--update-attachments".to_string()];
            let mut pass = |flag: &str, value: Option<String>| {
                if let Some(value) = value {
                    forwarded.extend([flag.to_string(), value]);
                }
            };
            pass("--config-root", text(args.config_root.as_ref()));
            pass("--claude-command", text(args.claude_command.as_ref()));
            pass("--codex-command", text(args.codex_command.as_ref()));
            // The bridge has to match the scode the attached agents run. The
            // package moves an attachment only when that scode is this one.
            pass(
                "--scode",
                std::env::current_exe()
                    .ok()
                    .map(|exe| exe.to_string_lossy().into_owned()),
            );
            pass(
                "--caller-argv",
                Some(serde_json::to_string(typed).expect("strings serialize")),
            );
            if args.plain {
                tell_plainly(&node, &entry, &forwarded, typed)
            } else {
                hand_over(&node, &entry, &forwarded)
            }
        });
    handed.unwrap_or_else(|stop| {
        stop.tell_update(args.plain);
        1
    })
}

/// Let the package do the work and tell a person what it reported. Its exit
/// code is this command's.
fn tell_plainly(
    node: &Path,
    entry: &Path,
    forwarded: &[String],
    typed: &[String],
) -> Result<i32, Stop> {
    let output = Command::new(node)
        .arg(entry)
        .args(forwarded)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| could_not_start(node, &error))?;
    let code = output.status.code().unwrap_or(1);
    match update_summary(&output.stdout) {
        Some(summary) => println!("{summary}"),
        // A failure that reported nothing a person can read is still told.
        None if code != 0 => {
            let report: Vec<String> = typed
                .iter()
                .filter(|word| *word != "--plain")
                .map(|word| shell_word(word))
                .collect();
            println!(
                "agent network attachments: result unknown\n  The update ended without a readable result (exit {code}). For its report: {}",
                report.join(" ")
            );
        }
        None => {}
    }
    Ok(code)
}

/// Quote one word for a POSIX shell; plain paths stay readable.
fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// What a person should read of an update result, or nothing when all is in order.
fn update_summary(report: &[u8]) -> Option<String> {
    let report: serde_json::Value = serde_json::from_slice(report).ok()?;
    let heading = match report.get("state")?.as_str()? {
        "up_to_date" => return None,
        "moved" => "moved to this version's bridge",
        "other_scode" => "left as they are",
        _ => "action needed",
    };
    let mut lines = vec![format!("agent network attachments: {heading}")];
    let list = |name: &str| report.get(name).and_then(|value| value.as_array()).cloned();
    for line in list("instructions").unwrap_or_default() {
        lines.push(format!("  {}", line.as_str()?));
    }
    for step in list("next").unwrap_or_default() {
        let argv: Vec<String> = step
            .get("argv")?
            .as_array()?
            .iter()
            .filter_map(|word| word.as_str().map(shell_word))
            .collect();
        lines.push(format!(
            "  {}: {}",
            step.get("why")?.as_str()?,
            argv.join(" ")
        ));
    }
    Some(lines.join("\n"))
}

/// The first release whose scode has `a2a update`. `install.sh` carries the
/// same number; a test holds the two together.
const UPDATE_SINCE: (u64, u64, u64) = (0, 2, 47);

/// Whether the release `tag` installs an scode that has `a2a update`. An older
/// scode reads those words as a prompt, so it must never be given them. A
/// pre-release counts as its version; a tag that names no version does not.
fn has_update(tag: &str) -> bool {
    let version = tag.split(['-', '+']).next().unwrap_or_default();
    super::update::parse_semver(version).is_some_and(|version| version >= UPDATE_SINCE)
}

/// After scode replaced itself with the release `tag` at `exe`: let the new
/// executable move what is attached, and say what a person has to know. The
/// update itself has already succeeded, so nothing here is an error of it.
pub(crate) fn after_update(exe: &Path, tag: &str) {
    if !has_update(tag) {
        return;
    }
    let moved = Command::new(exe)
        .args(["a2a", "update"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Some(summary) = moved.ok().and_then(|output| update_summary(&output.stdout)) {
        println!("{summary}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_without_the_package_says_how_to_proceed() {
        if !BUNDLED_SDK.is_empty() {
            return;
        }
        let typed = ["scode", "a2a", "setup", "claude"].map(String::from);
        let stop = bridge_entry(None, &typed).expect_err("no package to use");
        assert_eq!(stop.state, "needs_input");
        assert_eq!(
            stop.next[0].1,
            [
                "scode",
                "a2a",
                "setup",
                "claude",
                "--sdk",
                "/ABSOLUTE/PATH/node_modules/@sudocode/acp"
            ]
        );
    }

    #[test]
    fn the_package_is_written_once_under_its_commit() {
        let versions =
            std::env::temp_dir().join(format!("scode-a2a-unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&versions);
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let manifest = format!(r#"{{"sourceCommit":"{commit}","files":{{}}}}"#);
        let files: &[(&str, &[u8])] = &[
            ("dist/server.cjs", b"// entry"),
            ("package.json", b"{}"),
            ("manifest.json", manifest.as_bytes()),
        ];

        let package = unpack(&versions, files).expect("unpack");
        assert_eq!(
            package,
            versions
                .join(commit)
                .join("node_modules")
                .join("@sudocode")
                .join("acp"),
            "the layout an npm install of the archive produces"
        );
        assert_eq!(
            fs::read(package.join("dist").join("server.cjs")).unwrap(),
            b"// entry"
        );
        assert_eq!(
            fs::read_dir(&versions).unwrap().count(),
            1,
            "no staging folder is left behind"
        );

        // A later run reuses the folder and writes nothing.
        fs::write(package.join("dist").join("server.cjs"), b"// kept").unwrap();
        assert_eq!(unpack(&versions, files).expect("reuse"), package);
        assert_eq!(
            fs::read(package.join("dist").join("server.cjs")).unwrap(),
            b"// kept"
        );

        // A version folder without its manifest is never completed in place.
        fs::remove_file(package.join("manifest.json")).unwrap();
        let error = unpack(&versions, files).expect_err("incomplete folder");
        assert!(
            error.contains("remove that folder and run again"),
            "{error}"
        );

        fs::remove_dir_all(versions).unwrap();
    }

    #[test]
    fn a_package_without_a_commit_is_not_installed() {
        let versions =
            std::env::temp_dir().join(format!("scode-a2a-nocommit-{}", std::process::id()));
        let files: &[(&str, &[u8])] = &[("manifest.json", br#"{"sourceCommit":"main"}"#)];
        assert!(unpack(&versions, files).is_err());
        assert!(
            !versions.exists(),
            "nothing is created for a package it cannot place"
        );
    }

    #[test]
    fn a_folder_that_is_not_a_package_is_refused() {
        let directory =
            std::env::temp_dir().join(format!("scode-a2a-not-a-package-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let stop = bridge_entry(Some(&directory), &[]).expect_err("not a package");
        assert_eq!(stop.state, "needs_input");
        assert!(
            stop.error.contains("is not a bridge package"),
            "{}",
            stop.error
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_default_config_root_is_the_one_the_package_uses() {
        let package =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sdk/typescript/src/a2aSetup.ts");
        let source = fs::read_to_string(&package).expect("the bridge package's setup source");
        let parts = DEFAULT_CONFIG_ROOT
            .map(|part| format!("'{part}'"))
            .join(", ");
        assert!(
            source.contains(&format!("path.join(os.homedir(), {parts})")),
            "setupConfigRoot in {} no longer defaults to ~/{}",
            package.display(),
            DEFAULT_CONFIG_ROOT.join("/")
        );
    }

    #[test]
    fn an_update_in_order_says_nothing_after_scode_updated() {
        assert_eq!(update_summary(b""), None, "nothing is attached");
        assert_eq!(
            update_summary(br#"{"ok":true,"state":"up_to_date","frontends":[],"instructions":["x"],"next":[]}"#),
            None
        );
        assert_eq!(update_summary(b"updated scode fixture"), None);
        assert_eq!(update_summary(br#"{"ok":true}"#), None);
    }

    #[test]
    fn an_update_that_did_something_is_told_in_plain_lines() {
        let moved = update_summary(
            br#"{"ok":true,"state":"moved","frontends":[],"next":[],
                "instructions":["Claude Code: Start a new Claude Code session."]}"#,
        )
        .expect("a move is reported");
        assert_eq!(
            moved,
            "agent network attachments: moved to this version's bridge\n  Claude Code: Start a new Claude Code session."
        );

        let waiting = update_summary(
            br#"{"ok":false,"state":"needs_action","frontends":[],
                "instructions":["Codex: Still loaded: codex-a (/work/a b)."],
                "next":[{"why":"Run again once the old bridge has stopped",
                         "argv":["/opt/my tools/scode","a2a","update"]}]}"#,
        )
        .expect("a refusal is reported");
        assert_eq!(
            waiting,
            "agent network attachments: action needed\n  Codex: Still loaded: codex-a (/work/a b).\n  Run again once the old bridge has stopped: '/opt/my tools/scode' a2a update"
        );

        let other = update_summary(
            br#"{"ok":true,"state":"other_scode","frontends":[],"instructions":["Nothing was moved."],
                "next":[{"why":"Update the scode the attached agents run","argv":["/usr/local/bin/scode","update"]}]}"#,
        )
        .expect("another scode's attachments are named");
        assert!(
            other.starts_with("agent network attachments: left as they are\n"),
            "{other}"
        );
        assert!(
            other.ends_with(
                "  Update the scode the attached agents run: /usr/local/bin/scode update"
            ),
            "{other}"
        );
    }

    #[test]
    fn only_a_release_that_has_the_command_is_asked_to_move_attachments() {
        for tag in [
            "v0.2.47",
            "0.2.47",
            "v0.2.47-rc.1",
            "v0.2.100",
            "v0.10.0",
            "v1.0.0",
        ] {
            assert!(has_update(tag), "{tag}");
        }
        for tag in [
            "v0.2.46",
            "v0.2.46-rc.2",
            "v0.2.9",
            "v0.1.99",
            "nightly",
            "v0.2",
            "",
        ] {
            assert!(!has_update(tag), "{tag}");
        }
    }

    #[test]
    fn the_installer_asks_the_same_releases() {
        let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../install.sh");
        let source = fs::read_to_string(&installer).expect("the installer");
        let (major, minor, patch) = UPDATE_SINCE;
        let named = format!("A2A_UPDATE_SINCE=\"{major}.{minor}.{patch}\"");
        assert!(
            source.lines().any(|line| line == named),
            "{} and UPDATE_SINCE name different first releases with `a2a update`",
            installer.display()
        );
    }

    #[test]
    fn a_word_is_quoted_only_when_a_shell_would_split_or_expand_it() {
        assert_eq!(shell_word("/usr/local/bin/scode"), "/usr/local/bin/scode");
        assert_eq!(shell_word("--port=23262"), "--port=23262");
        assert_eq!(shell_word("a b"), "'a b'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word("$HOME"), "'$HOME'");
        assert_eq!(shell_word(""), "''");
    }
}
