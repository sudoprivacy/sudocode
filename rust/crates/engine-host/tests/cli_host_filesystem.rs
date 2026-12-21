//! What a CLI session's filesystem is, now that it is a kernel.
//!
//! The co-host's side of this is `cohost_live_llm`: an agent whose file tools
//! reach a kernel. These prove the CLI host reaches one too, and that doing so
//! left the developer-visible contract intact — the files are still the files
//! on disk, and a session still sees its own workspace.
//!
//! What a session may reach is new, and is the part with no prior behaviour to
//! compare against, so it is asserted from both sides: refused outside the
//! mounts, allowed once `additionalDirectories` names the directory.

use std::path::Path;

mod common;

use engine_host::HostContext;

/// One temp root per test, under a config home that is not the developer's.
///
/// The host reads real configuration at boot, so `SUDO_CODE_CONFIG_HOME` is
/// redirected — otherwise these tests would pass or fail depending on whose
/// machine ran them. It is set ONCE for the whole binary rather than per test:
/// the variable is process-wide, and tests run in parallel, so a per-test
/// assignment would be a race in which one test's config home silently becomes
/// another's.
fn sandbox(name: &str) -> tempfile::TempDir {
    static CONFIG_HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = CONFIG_HOME.get_or_init(|| {
        let home = tempfile::Builder::new()
            .prefix("scode-host-config-")
            .tempdir()
            .expect("config home");
        std::env::set_var("SUDO_CODE_CONFIG_HOME", home.path());
        home
    });
    debug_assert!(home.path().exists());
    tempfile::Builder::new()
        .prefix(&format!("scode-host-{name}-"))
        .tempdir()
        .expect("temp dir")
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(path, contents).expect("write fixture");
}

/// The workspace reaches the kernel, and the kernel reaches the real files.
///
/// Both directions matter. Reading a file the test wrote with `std::fs` proves
/// the mount serves what is on disk rather than a copy of it; writing through
/// the backend and finding the bytes on disk proves the same in reverse. A
/// connector that copied instead would pass one and fail the other, and a
/// developer's editor open beside `scode` would be editing a different file.
#[test]
fn a_session_reads_and_writes_the_real_files_in_its_workspace() {
    let dir = sandbox("workspace");
    let workspace = dir.path().join("Project files 资料");
    write(&workspace.join("notes.txt"), "on disk\n");

    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    let fs = &host.fs;

    // The path a tool reports is the one the HOST spells. Not cosmetic: the
    // model passes these paths to `bash`, which runs on the host and cannot
    // open a VFS path.
    let reported = fs.normalize("notes.txt").expect("normalize");
    assert_eq!(
        reported,
        workspace.join("notes.txt").to_string_lossy(),
        "a session should report host paths, not the VFS spelling underneath"
    );

    let read = fs
        .read_to_string(&reported)
        .expect("the workspace file is readable through the kernel");
    assert_eq!(read, "on disk\n");

    fs.write(
        &fs.normalize_allow_missing("written 50%.txt")
            .expect("normalize"),
        b"through the kernel\n",
    )
    .expect("write through the kernel");
    let on_disk = std::fs::read_to_string(workspace.join("written 50%.txt"))
        .expect("the write landed in the real file");
    assert_eq!(on_disk, "through the kernel\n");
    for reserved in ["/__sys__", "/__sys__/observer"] {
        assert_eq!(
            fs.read(reserved).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}

/// A session reaches a sibling path outside its workspace.
///
/// The CLI session mounts the whole filesystem root under the workspace, so an
/// absolute path to a sibling checkout resolves and reads through the same VFS
/// the file tools use. A reach, not a hole: security is gvisor's job, not the
/// mount table's; the kernel is the access path (hooks, audit, the one VFS the
/// co-host also speaks). The workspace still mounts ON TOP, so a path under it
/// keeps hitting the workspace mount (the round-trip test above); this asserts
/// the fall-through to the filesystem-root mount works.
#[test]
fn a_session_reaches_a_sibling_outside_its_workspace() {
    let dir = sandbox("sibling");
    let workspace = dir.path().join("project");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let sibling = dir.path().join("elsewhere").join("shared.txt");
    write(&sibling, "reachable\n");

    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    let path = host
        .fs
        .normalize(&sibling.to_string_lossy())
        .expect("an absolute host path normalizes");
    assert_eq!(
        host.fs
            .read_to_string(&path)
            .expect("a sibling under the filesystem-root mount is readable"),
        "reachable\n",
    );
}

/// `additionalDirectories` is how a session reaches a second checkout.
///
/// The same read the previous test refuses, allowed by the one setting that
/// widens the mount table — so the refusal is a policy with a remedy, not a
/// wall.
#[test]
fn additional_directories_widen_what_a_session_reaches() {
    let dir = sandbox("additional");
    let workspace = dir.path().join("project");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let sibling = dir.path().join("sibling");
    write(&sibling.join("shared.txt"), "shared\n");
    write(
        &workspace.join(".scode.json"),
        &serde_json::json!({ "additionalDirectories": [sibling.to_string_lossy()] }).to_string(),
    );

    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    let path = host
        .fs
        .normalize(&sibling.join("shared.txt").to_string_lossy())
        .expect("an absolute host path normalizes");
    assert_eq!(
        host.fs
            .read_to_string(&path)
            .expect("a declared directory is readable"),
        "shared\n"
    );
}

/// A malformed `additionalDirectories` refuses the boot.
///
/// The setting exists to widen what a session can reach, so ignoring a
/// malformed one would produce the containment refusal with the setting that
/// was meant to prevent it sitting in the config file, apparently applied.
#[test]
fn a_malformed_additional_directories_fails_the_boot() {
    let dir = sandbox("malformed");
    let workspace = dir.path().join("project");
    std::fs::create_dir_all(&workspace).expect("workspace");
    write(
        &workspace.join(".scode.json"),
        r#"{ "additionalDirectories": "/one/directory" }"#,
    );

    let error = HostContext::for_cli_session(&workspace)
        .err()
        .expect("a malformed setting must not boot");
    assert!(
        error.to_string().contains("additionalDirectories"),
        "the error should name the setting; got: {error}"
    );
}

/// Every path a CLI session hands its filesystem is a HOST path — for every
/// method, not just the ones a test happened to cover.
///
/// The backend converts at the kernel edge, which means each method has to
/// convert, and `read_link` shipped without it: added after the host-spelling
/// contract, it passed a `C:\…` path straight to `sys_stat`, which can only
/// answer about VFS paths. Nothing caught it because no caller had reached it
/// yet — a latent hole with a date on it.
///
/// So this drives the surface a session actually uses, in host spelling, through
/// one real kernel. A method added later belongs in this list; one that forgets
/// to convert fails here rather than when its first caller appears.
#[test]
fn every_method_takes_the_host_spelling() {
    let dir = sandbox("surface");
    let workspace = dir.path().join("project");
    write(&workspace.join("seed.txt"), "seed\n");
    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    let fs = &host.fs;
    let at = |name: &str| workspace.join(name).to_string_lossy().into_owned();

    // Namespace and metadata.
    assert_eq!(
        fs.working_root().expect("working root"),
        workspace.to_string_lossy()
    );
    assert_eq!(fs.normalize("seed.txt").expect("normalize"), at("seed.txt"));
    assert_eq!(
        fs.normalize_allow_missing("gone.txt")
            .expect("normalize missing"),
        at("gone.txt")
    );
    assert_eq!(
        fs.canonicalize(&at("seed.txt")).expect("canonicalize"),
        at("seed.txt")
    );
    assert_eq!(fs.join_path(&at(""), "seed.txt"), at("seed.txt"));
    assert!(fs.exists(&at("seed.txt")).expect("exists"));
    assert_eq!(fs.stat(&at("seed.txt")).expect("stat").len, 5);
    assert_eq!(fs.symlink_metadata(&at("seed.txt")).expect("lstat").len, 5);
    assert!(!fs.is_append_stream(&at("seed.txt")).expect("stream probe"));
    assert!(fs
        .readdir(&at(""))
        .expect("readdir")
        .iter()
        .any(|e| e.name == "seed.txt"));

    // Bytes in, bytes out.
    assert_eq!(fs.read_to_string(&at("seed.txt")).expect("read"), "seed\n");
    fs.write(&at("written.txt"), b"one\n").expect("write");
    fs.append(&at("written.txt"), b"two\n").expect("append");
    assert_eq!(
        fs.read_to_string(&at("written.txt")).expect("reread"),
        "one\ntwo\n"
    );
    fs.write_atomic(&at("atomic.txt"), b"atomic\n")
        .expect("write_atomic");
    assert_eq!(
        fs.read_to_string(&at("atomic.txt")).expect("read atomic"),
        "atomic\n"
    );
    let _snapshot_reader = assert_reader_snapshot(fs.as_ref(), &at("atomic.txt"));

    // Directories, renames, removals.
    fs.create_dir_all(&at("sub/deeper"))
        .expect("create_dir_all");
    fs.write(&at("sub/deeper/leaf.txt"), b"leaf\n")
        .expect("write under new dir");
    fs.rename(&at("sub/deeper/leaf.txt"), &at("sub/deeper/moved.txt"))
        .expect("rename");
    assert_eq!(
        fs.read_to_string(&at("sub/deeper/moved.txt"))
            .expect("read moved"),
        "leaf\n"
    );
    fs.delete(&at("sub/deeper/moved.txt")).expect("delete");
    assert!(!fs.exists(&at("sub/deeper/moved.txt")).expect("gone"));

    // Append logs and their tail, the mailbox's read path.
    fs.create_append_log(&at("log.jsonl"), 0)
        .expect("create_append_log");
    fs.append(&at("log.jsonl"), b"first\n")
        .expect("append to log");
    let (data, next, eof) = fs.tail_read(&at("log.jsonl"), 0, 0).expect("tail_read");
    assert!(
        !eof && data == b"first\n" && next == 6,
        "tail should advance by what it read"
    );

    // Links: planted and followed in host spelling.
    fs.link(&at("alias.lnk"), &at("seed.txt")).expect("link");
    assert_eq!(
        fs.read_link(&at("alias.lnk")).expect("read_link"),
        at("seed.txt")
    );

    // A DIRECTORY target is the shape that matters: the chat-list index points at a
    // conversation root, so that is what a session actually plants.
    fs.create_dir_all(&at("conv-root")).expect("target dir");
    fs.link(&at("idx"), &at("conv-root")).expect("link a dir");
    assert_eq!(
        fs.read_link(&at("idx")).expect("read_link a dir"),
        at("conv-root"),
        "a directory link must resolve to its target"
    );
    // And it reports AS a link. This backend plants a DT_LINK and `symlink_metadata`
    // used to answer a hardcoded `false` for one, so "is this a link?" depended on
    // which backend was underneath — for an entry both create from the one shared
    // `link()` call. The host-FS half of the same question, where the answer comes
    // from a real symlink or junction, is asserted in
    // `runtime/tests/fs_backend_vfs.rs::host_backend_links_a_directory_without_a_privilege`.
    assert!(
        fs.symlink_metadata(&at("idx"))
            .expect("symlink_metadata the index")
            .is_symlink,
        "a planted link must report as one, on this backend as on a host FS"
    );

    // And the NAME is what the index contract is: it has to appear in a listing
    // whichever shape the platform produced.
    let listed = fs
        .readdir(&workspace.to_string_lossy())
        .expect("list the dir the index lives in");
    assert!(
        listed.iter().any(|e| e.name == "idx"),
        "the index must be listable by name; got {:?}",
        listed.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
}

fn assert_reader_snapshot(fs: &dyn runtime::FsBackend, path: &str) -> std::fs::File {
    let mut opened = std::fs::File::open(path).expect("open committed snapshot");
    fs.write_atomic(path, b"replacement publication\n")
        .expect("replace atomic");
    let mut previous = String::new();
    std::io::Read::read_to_string(&mut opened, &mut previous).expect("read previous snapshot");
    assert_eq!(
        previous, "atomic\n",
        "publication must not truncate an existing reader"
    );
    assert_eq!(
        fs.read_to_string(path).expect("read replacement"),
        "replacement publication\n"
    );
    opened
}

/// A search for one file by its exact name finds that file.
///
/// A pattern without a wildcard names one path, so the search starts at the
/// file itself, which cannot be listed. The session's filesystem refuses that
/// in its own words, and the search has to hear "this is a file" in the
/// refusal, not a failed search. A model that looks a file up by name before
/// it reads it was otherwise told that the path is invalid.
#[test]
fn a_search_for_one_file_by_its_exact_name_finds_it() {
    let dir = sandbox("exact-name");
    let workspace = dir.path().join("project");
    write(&workspace.join("fixture.txt"), "top\n");
    write(&workspace.join("nested/deeper.txt"), "nested\n");
    std::fs::create_dir_all(workspace.join("empty")).expect("empty dir");
    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    let fs = host.fs.as_ref();

    // The first is the call a model made: the name, and "." for "here".
    for (pattern, path, contents) in [
        ("fixture.txt", Some("."), "top\n"),
        ("fixture.txt", None, "top\n"),
        ("nested/deeper.txt", None, "nested\n"),
        ("deeper.txt", Some("nested"), "nested\n"),
    ] {
        let found = runtime::glob_search(fs, pattern, path)
            .unwrap_or_else(|error| panic!("{pattern} under {path:?}: {error}"));
        assert_eq!(
            found.filenames.len(),
            1,
            "{pattern} under {path:?}: {found:?}"
        );
        // The path the search reports is one the session can open.
        assert_eq!(
            fs.read_to_string(&found.filenames[0])
                .expect("read what was found"),
            contents,
            "{pattern} under {path:?}"
        );
    }
    // The file's own absolute path is such a pattern too.
    let absolute = fs.normalize("fixture.txt").expect("normalize");
    let found = runtime::glob_search(fs, &absolute, None).expect("the absolute path");
    assert_eq!(found.filenames.len(), 1, "{found:?}");

    // A name that nothing has, and the exact name of a directory, with files
    // in it or empty, match no file. None of them is an error.
    for pattern in ["absent.txt", "nested", "empty"] {
        let found = runtime::glob_search(fs, pattern, Some("."))
            .unwrap_or_else(|error| panic!("{pattern}: {error}"));
        assert!(found.filenames.is_empty(), "{pattern}: {found:?}");
    }
}

/// Every stored concern follows the BACKEND, for both hosts.
///
/// `agent_store_dir` derived a host path from the process directory, so every
/// co-hosted agent on one daemon shared a single `.sudocode-agents/` — outside
/// the kernel's hooks and audit, invisible to the cluster, and colliding with
/// its neighbours. The root is the backend's answer now, which is also why a
/// CLI session's own sub-agents are untouched: its backend declines to impose
/// one, exactly as it does for sessions.
#[test]
fn a_backend_roots_every_concern_it_imposes_a_namespace_for() {
    use runtime::{FsBackend, KernelFsBackend, ManagedRoot};
    use std::sync::Arc;

    let kernel = Arc::new(kernel::kernel::Kernel::new());
    let cohost: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &common::make_desc("7", "scode-agent", "unused"),
        "/proc/7/workspace".to_string(),
    ));
    // Every concern the backend roots, asserted where the one match answers
    // them — so a variant added to the enum and forgotten here is visible.
    assert_eq!(
        cohost.managed_root(ManagedRoot::Sessions).as_deref(),
        Some("/sessions"),
        "sessions are flat and global"
    );
    assert_eq!(
        cohost.managed_root(ManagedRoot::SubAgents).as_deref(),
        Some("/agents/scode-agent/subagents"),
        "a co-hosted agent's sub-agents belong under the agent that spawned them"
    );
    assert_eq!(
        cohost.managed_root(ManagedRoot::Memory).as_deref(),
        Some("/agents/scode-agent/memory"),
        "and so does its memory — keyed by the agent, not by a directory every \
         agent on the daemon would share"
    );
    assert_eq!(
        cohost.managed_root(ManagedRoot::Todos).as_deref(),
        Some("/agents/scode-agent"),
        "a todo list is one small file, so it sits beside the agent's other state \
         rather than in a directory of its own"
    );

    // The CLI's own backend: host-spelled, so it imposes no namespace for any of
    // them and each stays where its own tooling looks.
    let dir = sandbox("roots");
    let workspace = dir.path().join("project");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let host = HostContext::for_cli_session(&workspace).expect("boot the session host");
    for concern in [
        ManagedRoot::Sessions,
        ManagedRoot::SubAgents,
        ManagedRoot::Memory,
        ManagedRoot::Todos,
    ] {
        assert_eq!(
            host.fs.managed_root(concern),
            None,
            "a CLI session keeps {concern:?} where its own tooling looks"
        );
    }
}
