//! Exercise the production TLS client through real scode processes and a local
//! HTTPS gateway. The native loader's per-process file override keeps platform
//! trust stores and developer credentials untouched.

mod common;
#[path = "support/https_gateway.rs"]
mod https_gateway;

use std::path::Path;

use https_gateway::HttpsGateway;
use serde_json::Value;

fn start_gateway(env: &common::TestEnv, host: &str) -> HttpsGateway {
    let path = env.config_home().join("sudocode.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let backend = config["auth_modes"]["api-key"]["anthropic"]["baseUrl"]
        .as_str()
        .unwrap();
    let gateway = HttpsGateway::start(env, backend, None);
    config["auth_modes"]["api-key"]["anthropic"]["baseUrl"] =
        format!("https://{host}:{}", gateway.port).into();
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    gateway
}

/// The client reaches the gateway directly: `NO_PROXY=*` bypasses a proxy
/// configured for every scheme, here a dead one, so a request that went
/// through it would fail as a proxy error instead of reaching the TLS check.
/// The gateway is dialled by name and by IP literal, which proxy matching
/// treats differently.
fn spawn_tls_client(env: &common::TestEnv, args: &[&str], ca: &Path) -> pty_expect::PtySession {
    const DEAD_PROXY: &str = "http://127.0.0.1:9";
    env.spawn_with_env(
        args,
        &[
            ("SSL_CERT_FILE", ca.to_str().unwrap()),
            ("SSL_CERT_DIR", ""),
            ("HTTPS_PROXY", DEAD_PROXY),
            ("https_proxy", DEAD_PROXY),
            ("HTTP_PROXY", DEAD_PROXY),
            ("http_proxy", DEAD_PROXY),
            ("NO_PROXY", "*"),
            ("no_proxy", "*"),
        ],
    )
}

#[test]
fn native_ca_trust_reaches_https_model_gateway_after_fresh_launch() {
    let env = common::TestEnv::new_mock("native-ca-trusted");
    let gateway = start_gateway(&env, "localhost");
    let prompt = env.prompt("Compute two plus two.", "single_turn_text");
    for expected_requests in 1..=2 {
        let mut cli = spawn_tls_client(&env, &["-p", &prompt], &gateway.ca);
        cli.expect("The answer is 4").expect("HTTPS model response");
        assert_eq!(cli.expect_eof().unwrap(), 0);
        assert_eq!(env.captured_message_count(), expected_requests);
    }
}

fn assert_tls_refusal(host: &str, trusted: bool, cause: &str) {
    let env = common::TestEnv::new_mock("native-ca-refusal");
    let gateway = start_gateway(&env, host);
    let unrelated = env.workspace_root().join("unrelated-ca.pem");
    let unrelated_ca =
        rcgen::generate_simple_self_signed(vec!["unrelated.invalid".into()]).unwrap();
    std::fs::write(&unrelated, unrelated_ca.cert.pem()).unwrap();
    let ca = if trusted { &gateway.ca } else { &unrelated };
    let prompt = env.prompt("Compute two plus two.", "single_turn_text");
    // Use the same foreground startup-input path as pty_retry_visibility.
    // A rendered prompt glyph alone does not establish input admission.
    let mut cli = spawn_tls_client(&env, &["--permission-mode", "read-only", &prompt], ca);
    cli.expect(cause).unwrap_or_else(|error| {
        let screen = cli.render(common::screen_contents);
        panic!("the actual certificate verification failure must be visible: {error}\nPTY screen:\n{screen}");
    });
    assert_eq!(
        env.captured_message_count(),
        0,
        "TLS refusal must precede the model request"
    );
    // The production network retry budget is independent of trust validation.
    // The PTY guard closes this owned child after its observed TLS refusal.
}

#[test]
fn native_ca_trust_does_not_accept_an_unknown_issuer() {
    assert_tls_refusal("localhost", false, "UnknownIssuer");
}

#[test]
fn native_ca_trust_still_checks_the_gateway_hostname() {
    assert_tls_refusal("127.0.0.1", true, r"certificate\s+not\s+valid\s+for\s+name");
}
