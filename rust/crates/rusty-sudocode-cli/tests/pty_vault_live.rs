//! Live acceptance for the builtin Vault plugin (sudoprivacy/sudocode#1458):
//! the real `scode vault tool` entry against a real `nexusd-cluster serve-user`
//! that loads the real, signed Vault plugin and follows its owner's grants
//! file, with a real HTTP server as the operations' target. Skipped unless
//! `SUDOCODE_VAULT_LIVE` points at those artifacts; `e2e/vault-live/run.sh`
//! fetches and checks them, then runs this file in a container,
//! `e2e/vault-live/run-native.sh` runs it on a host such as macOS arm64, and
//! the `Vault live PTY` workflow runs it on Linux, macOS arm64 and Windows.
//!
//! Every case scans what it produced for the canary secret: tool stdout (stderr
//! must be empty), the runtime's log and every process command line. The one
//! place the canary may arrive is the target of a granted operation.
#![cfg(any(target_os = "linux", vault_live))]

#[path = "support/vault_live.rs"]
mod vault_live;
#[path = "support/vault_tool.rs"]
mod vault_tool;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use vault_live::{
    canary, closed_endpoint, command_lines_containing, files_containing, operation, record,
    section, Answer, Home, Live, Runtime, Target,
};
use vault_tool::ToolRun;

const OWNER: &str = "alice";
const AGENT: &str = "vault-agent";
const SECRET_REF: &str = "live/present";
const LATER: &str = "2099-01-01T00:00:00Z";
const EARLIER: &str = "2020-01-01T00:00:00Z";
const CHARGE: &str = r#"{"operation":"charge","body":{"amount":"42"}}"#;

fn live() -> Option<Live> {
    let live = Live::from_env();
    if live.is_none() {
        eprintln!("SUDOCODE_VAULT_LIVE is unset; skipping the live Vault acceptance");
    }
    live
}

/// A runtime of `OWNER` that holds the canary at `SECRET_REF`, a target, and
/// the home of `AGENT`, whom the grants file grants `charge` at that target.
struct World {
    live: Live,
    data: PathBuf,
    runtime: Runtime,
    secret: String,
    target: Target,
    home: Home,
}

fn world(answer: Answer) -> Option<World> {
    let live = live()?;
    let data = live.path("data");
    let runtime = live.start(OWNER, &data, true);
    let secret = canary();
    live.seed(&runtime, OWNER, "live", "present", &secret);
    let target = Target::start(answer);
    live.grant(OWNER, &[charge(&target)], &[(AGENT, "charge", LATER)]);
    let home = home(&live, "home", &runtime.endpoint(), &agent(&live, AGENT));
    Some(World {
        live,
        data,
        runtime,
        secret,
        target,
        home,
    })
}

/// The operation `charge` at `target`: one body field, and one header and one
/// JSON field of the response returned.
fn charge(target: &Target) -> Value {
    let mut charge = operation("charge", SECRET_REF, target.origin(), "/v1/charge");
    charge["body"] = json!({"amount": "^[0-9]{1,6}$"});
    charge["response"] = json!({"headers": ["X-Request-Id"], "jsonFields": ["/id"]});
    charge
}

/// The bundle of a session agent `name` of `OWNER`.
fn agent(live: &Live, name: &str) -> PathBuf {
    live.agent(&live.path(&format!("{name}-bundle")), name, OWNER, 300)
}

/// A scode home that dials `endpoint` as `OWNER`'s agent with `bundle`.
fn home(live: &Live, name: &str, endpoint: &str, bundle: &Path) -> Home {
    let home = live.home(name);
    home.configure(&section(endpoint, OWNER, bundle));
    home
}

fn code(run: &ToolRun) -> &str {
    run.result["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {}", run.stdout))
}

/// The ids of the operations a listing returned.
fn listed(run: &ToolRun) -> Vec<&str> {
    run.result["operations"]
        .as_array()
        .unwrap_or_else(|| panic!("expected operations: {}", run.stdout))
        .iter()
        .map(|operation| operation["id"].as_str().expect("operation id"))
        .collect()
}

/// Whether `request` carries `secret` as its bearer credential.
fn carries(request: &str, secret: &str) -> bool {
    request
        .to_ascii_lowercase()
        .contains(&format!("authorization: bearer {secret}"))
}

/// The canary must appear nowhere but in the Vault's own store and at a
/// granted operation's target.
fn assert_unseen(runtime: &Runtime, outputs: &[&str], secret: &str) {
    for output in outputs {
        assert!(
            !output.contains(secret),
            "a tool output carried the canary: {output}"
        );
    }
    assert!(
        !runtime.log_text().contains(secret),
        "the runtime log carried the canary"
    );
    assert_eq!(command_lines_containing(secret), Vec::<String>::new());
}

/// A process that carries `marker` on its command line and waits for input.
#[cfg(not(windows))]
fn marked_process(marker: &str) -> std::process::Command {
    // Two commands keep the shell itself alive (a lone command may replace
    // it, marker and all), and `read` blocks without starting a child.
    let mut process = std::process::Command::new("sh");
    process.args(["-c", "read -r line; :", marker]);
    process
}

/// A process that carries `marker` on its command line and waits for input.
#[cfg(windows)]
fn marked_process(marker: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt as _;
    // `set /p` waits for a line without starting a child, and `rem` carries
    // the marker. The command is passed as written: cmd reads its own quoting.
    let mut process = std::process::Command::new("cmd");
    process.raw_arg(format!("/d /c \"set /p line= & rem {marker}\""));
    process
}

/// Every case trusts the command-line scan to find the canary if it were
/// there; a scan that saw nothing would pass them all. It must see a process
/// that carries a marker.
#[test]
fn the_command_line_scan_sees_a_marked_process() {
    let Some(_live) = live() else { return };
    let marker = canary();
    let mut process = marked_process(&marker)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn a marked process");
    // `spawn` returns before the kernel has published the new image's
    // arguments, so the marked command line appears a moment later.
    let deadline = Instant::now() + Duration::from_secs(10);
    let seen = loop {
        let seen = command_lines_containing(&marker);
        if !seen.is_empty() || Instant::now() >= deadline {
            break seen;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = process.kill();
    let _ = process.wait();
    assert_eq!(seen.len(), 1, "{seen:?}");
}

#[test]
fn a_granted_agent_lists_its_operation_and_a_use_sends_the_secret_once_to_its_target() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let list = world.home.run("list", "{}");
    let used = world.home.run("use", CHARGE);
    let requests = world.target.requests();
    let stored = files_containing(&world.data, &world.secret);
    record(
        "b_list_and_use",
        &json!({
            "list": list.result, "use": used.result,
            "requests_at_target": requests.len(),
            "plaintext_files_in_data_dir": stored,
        }),
    );
    assert_eq!(
        list.result,
        json!({"operations": [{
            "id": "charge", "ref": SECRET_REF, "method": "POST",
            "target": format!("{}/v1/charge", world.target.origin()),
            "body": {"amount": "^[0-9]{1,6}$"},
            "response": {"headers": ["X-Request-Id"], "jsonFields": ["/id"]},
            "expiresAt": LATER,
        }]}),
        "{}",
        list.stdout
    );
    assert_eq!(
        used.result,
        json!({
            "status": 200, "headers": {"x-request-id": "req-7"},
            "jsonFields": {"/id": "ch_1"}, "json": "read", "withheld": [],
        }),
        "{}",
        used.stdout
    );
    assert_eq!(requests.len(), 1, "requests at the target");
    assert!(requests[0].starts_with("POST /v1/charge "), "request line");
    assert!(carries(&requests[0], &world.secret), "bearer credential");
    assert!(requests[0].ends_with(r#"{"amount":"42"}"#), "request body");
    assert_unseen(&world.runtime, &[&list.stdout, &used.stdout], &world.secret);
    assert!(
        stored.is_empty(),
        "the canary is stored in plaintext: {stored:?}"
    );
}

#[test]
fn another_agent_of_the_same_owner_lists_nothing_and_its_use_is_refused() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let other = home(
        &world.live,
        "other-home",
        &world.runtime.endpoint(),
        &agent(&world.live, "other-agent"),
    );
    let list = other.run("list", "{}");
    let used = other.run("use", CHARGE);
    record(
        "f_other_agent",
        &json!({"list": list.result, "use": used.result}),
    );
    assert_eq!(listed(&list), Vec::<&str>::new(), "{}", list.stdout);
    assert_eq!(code(&used), "access_denied", "{}", used.stdout);
    assert_eq!(world.target.requests().len(), 0, "requests at the target");
    assert_unseen(&world.runtime, &[&list.stdout, &used.stdout], &world.secret);
}

/// The owner's grants file decides each call when it is made: an expired
/// grant, an operation the agent was never granted, a body outside the
/// operation's patterns, a grant that left the file and a file that stopped
/// being valid all refuse, with the runtime running throughout.
#[test]
fn a_use_the_grants_file_does_not_admit_is_refused_and_sends_nothing() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let origin = world.target.origin();
    let operations = [
        charge(&world.target),
        operation("lapsed", SECRET_REF, origin, "/v1/lapsed"),
        operation("refund", SECRET_REF, origin, "/v1/refund"),
    ];
    world.live.grant(
        OWNER,
        &operations,
        &[(AGENT, "charge", LATER), (AGENT, "lapsed", EARLIER)],
    );
    let list = world.home.run("list", "{}");
    let refused = [
        (r#"{"operation":"lapsed"}"#, "access_denied"),
        (r#"{"operation":"refund"}"#, "access_denied"),
        (r#"{"operation":"absent"}"#, "access_denied"),
        (
            r#"{"operation":"charge","body":{"amount":"forty"}}"#,
            "invalid_input",
        ),
        (
            r#"{"operation":"charge","body":{"amount":"42","currency":"usd"}}"#,
            "invalid_input",
        ),
        (r#"{"operation":"charge"}"#, "invalid_input"),
    ]
    .map(|(input, expected)| (world.home.run("use", input), expected));

    world.live.grant(OWNER, &operations, &[]);
    let removed = world.home.run("use", CHARGE);
    world.live.write_grants(OWNER, "{not json");
    let unreadable = [world.home.run("use", CHARGE), world.home.run("list", "{}")];

    assert_eq!(listed(&list), ["charge"], "{}", list.stdout);
    for (run, expected) in &refused {
        assert_eq!(code(run), *expected, "{}", run.stdout);
    }
    assert_eq!(code(&removed), "access_denied", "{}", removed.stdout);
    for run in &unreadable {
        assert_eq!(code(run), "operation_unavailable", "{}", run.stdout);
    }
    assert_eq!(world.target.requests().len(), 0, "requests at the target");
    let mut runs = vec![&list, &removed];
    runs.extend(refused.iter().map(|(run, _)| run));
    runs.extend(&unreadable);
    let results: Vec<&Value> = runs.iter().map(|run| &run.result).collect();
    record("g_not_admitted", &json!(results));
    let outputs: Vec<&str> = runs.iter().map(|run| run.stdout.as_str()).collect();
    assert_unseen(&world.runtime, &outputs, &world.secret);
}

#[test]
fn a_secret_the_target_returns_is_withheld_from_the_tool_result() {
    let Some(world) = world(Answer::EchoCredential) else {
        return;
    };
    let mut echo = operation("echo", SECRET_REF, world.target.origin(), "/v1/echo");
    echo["response"] = json!({
        "headers": ["X-Echo", "X-Request-Id"],
        "jsonFields": ["/token", "/ok"],
    });
    world.live.grant(OWNER, &[echo], &[(AGENT, "echo", LATER)]);
    let used = world.home.run("use", r#"{"operation":"echo"}"#);
    let requests = world.target.requests();
    record("j_withheld", &used.result);
    assert_eq!(
        used.result,
        json!({
            "status": 200, "headers": {"x-request-id": "req-7"},
            "jsonFields": {"/ok": true}, "json": "read",
            "withheld": ["X-Echo", "/token"],
        }),
        "{}",
        used.stdout
    );
    assert_eq!(requests.len(), 1, "requests at the target");
    assert!(carries(&requests[0], &world.secret), "bearer credential");
    assert_unseen(&world.runtime, &[&used.stdout], &world.secret);
}

/// The target has the request and never answers. The runtime gives up after
/// its own budget, the tool says the outcome is unknown, and nothing sends the
/// request a second time.
#[test]
fn a_target_that_never_answers_leaves_the_outcome_unknown_after_one_request() {
    let Some(world) = world(Answer::Never) else {
        return;
    };
    let used = world.home.run("use", CHARGE);
    let requests = world.target.requests();
    record(
        "k_unknown_outcome",
        &json!({"use": used.result, "requests_at_target": requests.len()}),
    );
    assert_eq!(code(&used), "outcome_unknown", "{}", used.stdout);
    assert_eq!(requests.len(), 1, "requests at the target");
    assert!(carries(&requests[0], &world.secret), "bearer credential");
    assert_unseen(&world.runtime, &[&used.stdout], &world.secret);
}

#[test]
fn the_runtime_itself_refuses_an_agent_that_is_its_own_owner() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    // Owner SAN and server name match, so only the runtime can refuse it:
    // an agent identity must differ from the owner it acts for.
    let owner_itself = home(
        &world.live,
        "owner-home",
        &world.runtime.endpoint(),
        &agent(&world.live, OWNER),
    );
    let list = owner_itself.run("list", "{}");
    let used = owner_itself.run("use", CHARGE);
    record(
        "c_owner_as_agent",
        &json!({"list": list.result, "use": used.result}),
    );
    assert_eq!(code(&list), "access_denied", "{}", list.stdout);
    assert_eq!(code(&used), "access_denied", "{}", used.stdout);
    assert_eq!(world.target.requests().len(), 0, "requests at the target");
    assert_unseen(&world.runtime, &[&list.stdout, &used.stdout], &world.secret);
}

#[test]
fn another_owners_agent_never_reaches_this_owners_vault() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let bob = world
        .live
        .agent(&world.live.path("bob"), "bob-agent", "bob", 300);
    let bobs = world.live.home("bob-home");
    bobs.configure(&section(&world.runtime.endpoint(), "bob", &bob));
    let list = bobs.run("list", "{}");
    let used = bobs.run("use", CHARGE);
    record(
        "c_other_owner",
        &json!({"list": list.result, "use": used.result}),
    );
    // Bob's settings expect bob's runtime; alice's runtime cannot prove that
    // name, so the connection fails before any Vault call.
    assert_eq!(code(&list), "vault_unavailable", "{}", list.stdout);
    assert_eq!(code(&used), "vault_unavailable", "{}", used.stdout);
    assert_eq!(world.target.requests().len(), 0, "requests at the target");
    assert_unseen(&world.runtime, &[&list.stdout, &used.stdout], &world.secret);
}

#[test]
fn a_runtime_without_the_vault_plugin_or_no_runtime_is_vault_unavailable() {
    let Some(live) = live() else {
        return;
    };
    let runtime = live.start(OWNER, &live.path("data"), false);
    let bundle = agent(&live, AGENT);
    let without_plugin = home(&live, "plugin-less-home", &runtime.endpoint(), &bundle);
    let without_runtime = home(&live, "runtime-less-home", &closed_endpoint(), &bundle);
    let runs = [
        without_plugin.run("list", "{}"),
        without_plugin.run("use", CHARGE),
        without_runtime.run("list", "{}"),
        without_runtime.run("use", CHARGE),
    ];
    let results: Vec<&Value> = runs.iter().map(|run| &run.result).collect();
    record("d_service_missing", &json!(results));
    for run in &runs {
        assert_eq!(code(run), "vault_unavailable", "{}", run.stdout);
        assert_ne!(run.result["error"]["message"], "", "{}", run.stdout);
    }
}

#[test]
fn a_replaced_bundle_is_read_again_on_the_next_call() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let dir = world.live.path("rotating");
    let rotating = home(
        &world.live,
        "rotating-home",
        &world.runtime.endpoint(),
        &dir,
    );
    world.live.agent(&dir, AGENT, OWNER, 300);
    let first = rotating.run("list", "{}");
    world.live.agent(&dir, AGENT, "bob", 300);
    let foreign = rotating.run("list", "{}");
    world.live.agent(&dir, AGENT, OWNER, 300);
    let renewed = rotating.run("list", "{}");
    record(
        "e_replaced_bundle",
        &json!({
            "first": first.result, "foreign_generation": foreign.result,
            "renewed": renewed.result,
        }),
    );
    assert_eq!(listed(&first), ["charge"], "{}", first.stdout);
    assert_eq!(code(&foreign), "owner_mismatch", "{}", foreign.stdout);
    assert_eq!(listed(&renewed), ["charge"], "{}", renewed.stdout);
    assert_unseen(
        &world.runtime,
        &[&first.stdout, &foreign.stdout, &renewed.stdout],
        &world.secret,
    );
}

#[test]
fn a_revoked_agent_is_refused_after_the_next_list_refresh_and_others_keep_access() {
    let Some(world) = world(Answer::Ok) else {
        return;
    };
    let revoked_bundle = agent(&world.live, "revoked-agent");
    let revoked = home(
        &world.live,
        "revoked-home",
        &world.runtime.endpoint(),
        &revoked_bundle,
    );
    world.live.grant(
        OWNER,
        &[charge(&world.target)],
        &[(AGENT, "charge", LATER), ("revoked-agent", "charge", LATER)],
    );

    let before = revoked.run("list", "{}");
    world.live.revoke(&revoked_bundle);
    // The runtime rereads its revocation list every 10 seconds.
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let after = revoked.run("list", "{}");
        if after.result.get("error").is_some() || Instant::now() >= deadline {
            break after;
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let used = revoked.run("use", CHARGE);
    let other_agent = world.home.run("list", "{}");
    record(
        "i_revoked_agent",
        &json!({
            "before": before.result, "after": after.result, "use_after": used.result,
            "other_agent_after": other_agent.result,
        }),
    );
    assert_eq!(listed(&before), ["charge"], "{}", before.stdout);
    assert_eq!(code(&after), "access_denied", "{}", after.stdout);
    assert_eq!(code(&used), "access_denied", "{}", used.stdout);
    assert_eq!(listed(&other_agent), ["charge"], "{}", other_agent.stdout);
    assert_eq!(world.target.requests().len(), 0, "requests at the target");
    assert_unseen(&world.runtime, &[&used.stdout], &world.secret);
}

#[test]
fn a_restarted_runtime_still_holds_the_secret() {
    let Some(live) = live() else {
        return;
    };
    let data = live.path("data");
    let secret = canary();
    let target = Target::start(Answer::Ok);
    live.grant(OWNER, &[charge(&target)], &[(AGENT, "charge", LATER)]);
    let bundle = agent(&live, AGENT);
    let before = {
        let runtime = live.start(OWNER, &data, true);
        live.seed(&runtime, OWNER, "live", "present", &secret);
        home(&live, "home-before", &runtime.endpoint(), &bundle).run("use", CHARGE)
    };
    let runtime = live.start(OWNER, &data, true);
    let after = home(&live, "home-after", &runtime.endpoint(), &bundle).run("use", CHARGE);
    let requests = target.requests();
    record(
        "h_restart",
        &json!({
            "before": before.result, "after": after.result,
            "requests_at_target": requests.len(),
        }),
    );
    assert_eq!(before.result["status"], 200, "{}", before.stdout);
    assert_eq!(after.result["status"], 200, "{}", after.stdout);
    assert_eq!(requests.len(), 2, "requests at the target");
    assert!(
        requests.iter().all(|request| carries(request, &secret)),
        "bearer credential"
    );
    assert_unseen(&runtime, &[&before.stdout, &after.stdout], &secret);
    assert_eq!(files_containing(&data, &secret), Vec::<PathBuf>::new());
}
