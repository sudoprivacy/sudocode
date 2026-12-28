//! The builtin Vault tools through the real `scode` binary, without a runtime:
//! settings refusals, input checks, and credential checks on bundles with
//! nexus's agent certificate profile, each of which stops a tool before it
//! dials. Every run must leave stderr empty and print exactly one JSON object.
use std::fs;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lib::transport_primitives::{user_runtime_server_name, AgentCredential};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use vault_tool::ToolRun;

#[path = "support/vault_tool.rs"]
mod vault_tool;

const OWNER: &str = "vault-test-owner";
const DEPLOY: &str = r#"{"operation":"deploy-api","body":{"service":"billing"}}"#;

/// One isolated scode environment: home, config home, project and credential
/// directories under one temporary root.
struct Env {
    root: TempDir,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("temporary root");
        for dir in ["home", "config", "project"] {
            fs::create_dir_all(root.path().join(dir)).expect("fixture directory");
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn credentials(&self) -> PathBuf {
        self.path("credentials")
    }

    /// A valid section.
    fn vault(&self, endpoint: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "owner": OWNER,
            "credentialDir": self.credentials(),
        })
    }
    fn write_user_vault(&self, vault: &Value) {
        write_json(
            &self.path("config").join("settings.json"),
            &json!({ "vault": vault }),
        );
    }

    /// Run `scode vault tool <tool>` from the project with `input` on stdin.
    fn run(&self, tool: &str, input: &str) -> ToolRun {
        vault_tool::run(
            &self.path("project"),
            &self.path("home"),
            &self.path("config"),
            tool,
            input,
        )
    }

    /// The refusal codes of `list` and of `use`, in that order.
    fn codes(&self) -> [String; 2] {
        [("list", "{}"), ("use", DEPLOY)]
            .map(|(tool, input)| code(&self.run(tool, input).result).to_owned())
    }
}
/// CA, certificate and key PEMs of one credential bundle.
struct Bundle {
    ca: Vec<u8>,
    cert: Vec<u8>,
    key: Vec<u8>,
}

/// A session agent credential for `owner`, valid throughout this century.
fn mint(owner: &str) -> Bundle {
    mint_between(owner, 2000, 2099)
}

/// A zone CA and a session agent certificate for `owner` that it signed, valid
/// from `from_year` to `to_year`, with the agent and owner identity SANs nexus
/// issues. Built with rcgen: nexus's certgen crate needs `protoc`, so it is a
/// Linux-only dev-dependency, and these cases run on every platform.
fn mint_between(owner: &str, from_year: i32, to_year: i32) -> Bundle {
    let ca_key = KeyPair::generate().expect("CA key");
    let mut ca = CertificateParams::default();
    ca.distinguished_name
        .push(DnType::CommonName, "vault-test zone CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_pem = ca.self_signed(&ca_key).expect("CA certificate").pem();
    let issuer = Issuer::from_ca_cert_pem(&ca_pem, ca_key).expect("issuer");
    let key = KeyPair::generate().expect("agent key");
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![
        SanType::URI(
            lib::agent_identity::agent_identity_uri("vault-agent")
                .try_into()
                .expect("agent URI"),
        ),
        SanType::URI(
            lib::agent_identity::owner_uri(owner)
                .try_into()
                .expect("owner URI"),
        ),
    ];
    params.not_before = rcgen::date_time_ymd(from_year, 1, 1);
    params.not_after = rcgen::date_time_ymd(to_year, 1, 1);
    let cert = params.signed_by(&key, &issuer).expect("certificate");
    Bundle {
        ca: ca_pem.into_bytes(),
        cert: cert.pem().into_bytes(),
        key: key.serialize_pem().into_bytes(),
    }
}

/// Write `bundle` with the mint's own manifest layout, naming `server_name`.
fn write_bundle(dir: &Path, bundle: &Bundle, server_name: &str) {
    fs::create_dir_all(dir).expect("bundle directory");
    let mut manifest = AgentCredential::for_bundle("vault-agent");
    server_name.clone_into(&mut manifest.server_name);
    fs::write(dir.join(&manifest.ca), &bundle.ca).expect("CA");
    fs::write(dir.join(&manifest.cert), &bundle.cert).expect("certificate");
    fs::write(dir.join(&manifest.key), &bundle.key).expect("key");
    manifest.write_to(dir).expect("manifest");
}

fn runtime_name() -> String {
    user_runtime_server_name(OWNER).expect("runtime server name")
}

fn write_json(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().expect("parent")).expect("settings directory");
    fs::write(path, value.to_string()).expect("settings file");
}

/// A listener the test owns, as an https endpoint.
fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let endpoint = format!("https://{}", listener.local_addr().expect("address"));
    (listener, endpoint)
}

fn assert_never_contacted(listener: &TcpListener) {
    match listener.accept() {
        Err(error) if error.kind() == ErrorKind::WouldBlock => {}
        other => panic!("the endpoint was contacted: {other:?}"),
    }
}

/// An https endpoint on a port nothing listens on.
fn closed_endpoint() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("https://{address}")
}

fn code(result: &Value) -> &str {
    result["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {result}"))
}

fn message(result: &Value) -> &str {
    result["error"]["message"].as_str().expect("message")
}

/// Set `pointer` in `target`, adding an object member or replacing an array item.
fn set(target: &mut Value, pointer: &str, value: Value) {
    let (parent, key) = pointer.rsplit_once('/').expect("pointer");
    match target.pointer_mut(parent).expect("parent") {
        Value::Object(members) => {
            members.insert(key.to_owned(), value);
        }
        Value::Array(items) => items[key.parse::<usize>().expect("index")] = value,
        other => panic!("cannot set {pointer} in {other}"),
    }
}

#[test]
fn without_a_vault_section_both_tools_refuse_as_not_configured() {
    let env = Env::new();
    for (tool, input) in [("list", "{}"), ("use", DEPLOY)] {
        let result = env.run(tool, input).result;
        assert_eq!(code(&result), "not_configured", "{result}");
        assert!(message(&result).contains("settings.json"), "{result}");
    }
}

#[test]
fn a_vault_section_in_project_or_local_settings_is_refused_naming_the_file() {
    let env = Env::new();
    let (listener, endpoint) = listener();
    let vault = env.vault(&endpoint);
    env.write_user_vault(&vault);
    let project = env.path("project");
    let settings = project.join(".nexus").join("sudocode");
    for path in [
        settings.join("settings.json"),
        settings.join("settings.local.json"),
        project.join(".scode.json"),
    ] {
        write_json(&path, &json!({ "vault": vault }));
        for (tool, input) in [("list", "{}"), ("use", DEPLOY)] {
            let result = env.run(tool, input).result;
            assert_eq!(code(&result), "project_config_refused", "{result}");
            assert!(
                message(&result).contains(&path.display().to_string()),
                "names {}: {result}",
                path.display()
            );
        }
        fs::remove_file(&path).expect("remove project settings");
    }
    assert_never_contacted(&listener);
}

/// Each case breaks one rule of an otherwise valid section and must be refused
/// with a message that names the settings file and contains `expected`.
fn assert_each_refused(env: &Env, valid: &Value, cases: &[(&str, Value, &str)]) {
    for (pointer, value, expected) in cases {
        let mut vault = valid.clone();
        set(&mut vault, pointer, value.clone());
        env.write_user_vault(&vault);
        let result = env.run("list", "{}").result;
        assert_eq!(
            code(&result),
            "invalid_settings",
            "{pointer} = {value}: {result}"
        );
        let message = message(&result);
        assert!(message.contains(expected), "{pointer} = {value}: {message}");
        assert!(
            message.contains("settings.json"),
            "names the file: {message}"
        );
    }
}

#[test]
fn each_invalid_section_rule_is_refused_with_its_own_message() {
    let env = Env::new();
    let (listener, endpoint) = listener();
    let valid = env.vault(&endpoint);
    let cases = [
        ("/endpoint", json!("http://127.0.0.1:1"), "endpoint"),
        ("/owner", json!(""), "owner"),
        (
            "/credentialDir",
            json!("relative/credentials"),
            "credentialDir",
        ),
        ("/extra", json!(true), "unknown field `extra`"),
        // Operations are the owner's, in the runtime's grants file.
        ("/operations", json!([]), "unknown field `operations`"),
    ];
    assert_each_refused(&env, &valid, &cases);
    assert_never_contacted(&listener);
}

#[test]
fn tool_input_of_the_wrong_shape_is_refused_before_any_credential_or_network_access() {
    let env = Env::new();
    let (listener, endpoint) = listener();
    env.write_user_vault(&env.vault(&endpoint));
    assert!(!env.credentials().exists(), "no credential to read");
    let cases = [
        (
            "use",
            r#"{"operation":"deploy-api","body":{"service":"billing"},"extra":1}"#,
        ),
        (
            "use",
            r#"{"operation":"deploy-api","params":{"target":"orders_v2"}}"#,
        ),
        ("use", r#"{"operation":"deploy-api","body":{"service":7}}"#),
        ("use", r#"{"body":{"service":"billing"}}"#),
        ("use", "not json"),
        ("list", r#"{"operation":"deploy-api"}"#),
    ];
    for (tool, input) in cases {
        let result = env.run(tool, input).result;
        assert_eq!(code(&result), "invalid_input", "{tool} {input}: {result}");
    }
    assert_never_contacted(&listener);
}

/// Run both tools against a test-owned endpoint after `prepare` shapes the
/// bundle, and check the credential problem stopped each before any dial.
fn credential_codes(prepare: impl FnOnce(&Path)) -> [String; 2] {
    let env = Env::new();
    let (listener, endpoint) = listener();
    env.write_user_vault(&env.vault(&endpoint));
    prepare(&env.credentials());
    let codes = env.codes();
    assert_never_contacted(&listener);
    codes
}
#[test]
fn a_missing_credential_directory_or_file_is_credential_missing() {
    assert_eq!(credential_codes(|_| {}), ["credential_missing"; 2]);
    let missing_key = credential_codes(|dir| {
        write_bundle(dir, &mint(OWNER), &runtime_name());
        fs::remove_file(dir.join("agent-key.pem")).expect("remove key");
    });
    assert_eq!(missing_key, ["credential_missing"; 2]);
}

#[test]
fn a_malformed_manifest_or_certificate_is_credential_invalid() {
    let manifest = credential_codes(|dir| {
        write_bundle(dir, &mint(OWNER), &runtime_name());
        fs::write(dir.join("credential.json"), "{not json").expect("manifest");
    });
    assert_eq!(manifest, ["credential_invalid"; 2]);
    let certificate = credential_codes(|dir| {
        write_bundle(dir, &mint(OWNER), &runtime_name());
        fs::write(dir.join("agent.pem"), "not a certificate").expect("certificate");
    });
    assert_eq!(certificate, ["credential_invalid"; 2]);
    let outside = credential_codes(|dir| {
        let elsewhere = dir.with_file_name("elsewhere");
        write_bundle(&elsewhere, &mint(OWNER), &runtime_name());
        fs::create_dir_all(dir).expect("bundle directory");
        let mut manifest = AgentCredential::for_bundle("vault-agent");
        manifest.server_name = runtime_name();
        manifest.ca = "../elsewhere/ca.pem".to_string();
        manifest.cert = "../elsewhere/agent.pem".to_string();
        manifest.key = "../elsewhere/agent-key.pem".to_string();
        manifest.write_to(dir).expect("manifest");
    });
    assert_eq!(outside, ["credential_invalid"; 2]);
    let nested = credential_codes(|dir| {
        write_bundle(&dir.join("generation"), &mint(OWNER), &runtime_name());
        let mut manifest = AgentCredential::for_bundle("vault-agent");
        manifest.server_name = runtime_name();
        manifest.ca = "generation/ca.pem".to_string();
        manifest.cert = "generation/agent.pem".to_string();
        manifest.key = "generation/agent-key.pem".to_string();
        manifest.write_to(dir).expect("manifest");
    });
    assert_eq!(nested, ["credential_invalid"; 2]);
}

/// Two generations of one agent's bundle, each with its own CA and key, as an
/// in-place rewrite produces them. Every mix of their files is what a read
/// that straddles the rewrite can see; none of them may be dialled with.
#[test]
fn every_mix_of_two_generations_is_credential_inconsistent() {
    let generations = [mint(OWNER), mint(OWNER)];
    for mix in 0..8_usize {
        let pick = |file: usize| &generations[(mix >> file) & 1];
        let bundle = Bundle {
            ca: pick(0).ca.clone(),
            cert: pick(1).cert.clone(),
            key: pick(2).key.clone(),
        };
        let env = Env::new();
        env.write_user_vault(&env.vault(&closed_endpoint()));
        write_bundle(&env.credentials(), &bundle, &runtime_name());
        let expected = if mix == 0 || mix == 7 {
            "vault_unavailable"
        } else {
            "credential_inconsistent"
        };
        assert_eq!(env.codes(), [expected; 2], "mix {mix:03b}");
    }
}

/// A bundle file that is a link is refused even when it points at a valid
/// bundle, so "inside the bundle" holds on disk and not only in the name. The
/// credential directory itself may be a link, as a `current` link switched
/// between generation directories is.
#[test]
fn a_linked_bundle_file_is_refused_and_a_linked_bundle_directory_is_followed() {
    let env = Env::new();
    let generation = env.path("generation-1");
    write_bundle(&generation, &mint(OWNER), &runtime_name());
    let mut vault = env.vault(&closed_endpoint());
    link(&generation, &env.credentials());
    env.write_user_vault(&vault);
    assert_eq!(env.codes(), ["vault_unavailable"; 2]);

    let linked = env.path("linked-certificate");
    fs::create_dir_all(&linked).expect("bundle directory");
    for name in ["credential.json", "ca.pem", "agent-key.pem"] {
        fs::copy(generation.join(name), linked.join(name)).expect("bundle file");
    }
    link(&generation.join("agent.pem"), &linked.join("agent.pem"));
    set(&mut vault, "/credentialDir", json!(linked));
    env.write_user_vault(&vault);
    assert_eq!(env.codes(), ["credential_invalid"; 2]);
}

fn link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("link");
    #[cfg(windows)]
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link).expect("directory link");
    } else {
        std::os::windows::fs::symlink_file(target, link).expect("file link");
    }
}

/// An endpoint that accepts connections and never answers must not hold the
/// agent's turn: each tool gives up within its connection budget, having sent
/// nothing.
#[test]
fn a_silent_endpoint_is_vault_unavailable_within_each_tools_budget() {
    let env = Env::new();
    let (listener, endpoint) = listener();
    env.write_user_vault(&env.vault(&endpoint));
    write_bundle(&env.credentials(), &mint(OWNER), &runtime_name());
    for (tool, input, budget) in [("list", "{}", 18), ("use", DEPLOY, 28)] {
        let started = Instant::now();
        let result = env.run(tool, input).result;
        let elapsed = started.elapsed();
        assert_eq!(code(&result), "vault_unavailable", "{tool}: {result}");
        assert!(
            elapsed < Duration::from_secs(budget),
            "{tool} took {elapsed:?}"
        );
    }
    drop(listener);
}
#[test]
fn an_expired_certificate_is_credential_expired() {
    let expired = credential_codes(|dir| {
        write_bundle(dir, &mint_between(OWNER, 2000, 2001), &runtime_name());
    });
    assert_eq!(expired, ["credential_expired"; 2]);
}

#[test]
fn a_future_certificate_is_credential_not_yet_valid() {
    let future = credential_codes(|dir| {
        write_bundle(dir, &mint_between(OWNER, 2099, 2100), &runtime_name());
    });
    assert_eq!(future, ["credential_not_yet_valid"; 2]);
}

#[test]
fn another_owners_certificate_is_owner_mismatch() {
    let other = credential_codes(|dir| {
        write_bundle(dir, &mint("someone-else"), &runtime_name());
    });
    assert_eq!(other, ["owner_mismatch"; 2]);
}

#[test]
fn a_bundle_naming_another_server_is_server_name_mismatch() {
    let cluster = credential_codes(|dir| {
        write_bundle(dir, &mint(OWNER), "nexus-node");
    });
    assert_eq!(cluster, ["server_name_mismatch"; 2]);
}

#[test]
fn a_closed_endpoint_is_vault_unavailable_rather_than_a_credential_problem() {
    let env = Env::new();
    env.write_user_vault(&env.vault(&closed_endpoint()));
    write_bundle(&env.credentials(), &mint(OWNER), &runtime_name());
    assert_eq!(env.codes(), ["vault_unavailable"; 2]);
}

#[test]
fn no_tool_result_carries_key_or_certificate_material() {
    let env = Env::new();
    env.write_user_vault(&env.vault(&closed_endpoint()));
    let bundle = mint(OWNER);
    write_bundle(&env.credentials(), &bundle, &runtime_name());
    for (tool, input) in [("list", "{}"), ("use", DEPLOY)] {
        let run = env.run(tool, input);
        assert_eq!(code(&run.result), "vault_unavailable", "{}", run.stdout);
        assert!(!run.stdout.contains("-----BEGIN"), "{}", run.stdout);
        for pem in [&bundle.ca, &bundle.cert, &bundle.key] {
            for line in String::from_utf8_lossy(pem)
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with("-----"))
            {
                assert!(!run.stdout.contains(line), "PEM material in the output");
            }
        }
    }
}
