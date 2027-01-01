//! A real confined nexus runtime for the live Vault acceptance: the released
//! `nexusd-cluster serve-user` with the signed Vault plugin and its owner's
//! grants file, credentials from nexus's own certgen, a real HTTP target, and
//! isolated scode homes that run the real `scode vault tool` entry against it.
//!
//! `SUDOCODE_VAULT_LIVE` names a directory holding `nexusd-cluster` and
//! the platform's signed plugin library in `plugins/` (`libnexus_vault.so`,
//! `libnexus_vault.dylib` or `nexus_vault.dll`, with its `.sig`), as
//! `e2e/vault-live/lib.sh` lays it out.

use std::cell::RefCell;
use std::collections::hash_map::RandomState;
use std::fs::{self, File};
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexus_raft::transport::{
    generate_crl, generate_session_agent_cert, generate_user_runtime_cert, generate_zone_ca,
    serial_from_cert_pem, user_runtime_server_name, AgentCredential,
};
use nexus_vfs_client::NexusVfsClient;
use serde_json::{json, Value};
use service_host::vault_client::{self, proto};
use tempfile::TempDir;

use super::vault_tool::{self, ToolRun};

const READY: &str = "confined user runtime ready";
const LOG_FILTER: &str = "info,h2=warn,hyper=warn,tower=warn,tonic=warn";

/// One CA and a scratch root shared by every runtime and agent in a test.
pub struct Live {
    artifacts: PathBuf,
    root: TempDir,
    ca: Vec<u8>,
    ca_key: Vec<u8>,
    /// Serials the CA has revoked, in the order they were revoked.
    revoked: RefCell<Vec<Vec<u8>>>,
}

/// A running `serve-user` process. Dropping it kills the process.
pub struct Runtime {
    child: Child,
    port: u16,
    log: PathBuf,
}

/// An isolated scode home whose user-layer settings point at a runtime.
pub struct Home {
    dir: PathBuf,
}

impl Live {
    /// The live fixture, or `None` when `SUDOCODE_VAULT_LIVE` is unset.
    pub fn from_env() -> Option<Self> {
        let artifacts = PathBuf::from(std::env::var_os("SUDOCODE_VAULT_LIVE")?);
        let (ca, ca_key) = generate_zone_ca("vault-live").expect("zone CA");
        let live = Self {
            artifacts,
            root: tempfile::tempdir().expect("scratch root"),
            ca,
            ca_key,
            revoked: RefCell::default(),
        };
        live.publish_crl();
        Some(live)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// Revoke the agent certificate in the bundle at `dir`. Runtimes refuse it
    /// once they next read the revocation list.
    pub fn revoke(&self, dir: &Path) {
        let credential = AgentCredential::load(dir).expect("bundle to revoke");
        let serial = serial_from_cert_pem(&credential.cert_pem).expect("certificate serial");
        self.revoked.borrow_mut().push(serial);
        self.publish_crl();
    }

    /// Sign the current revocation list, numbered one past the last, and
    /// replace `crl.pem` whole so a runtime never reads a partial file.
    fn publish_crl(&self) {
        let revoked = self.revoked.borrow();
        let number = u64::try_from(revoked.len() + 1).expect("revocation list number");
        let crl = generate_crl(revoked.as_slice(), number, &self.ca, &self.ca_key)
            .expect("sign the revocation list");
        let next = self.path("crl.pem.next");
        fs::write(&next, crl).expect("write the revocation list");
        fs::rename(&next, self.path("crl.pem")).expect("publish the revocation list");
    }

    /// Replace `owner`'s grants file whole, so a runtime never reads a partial
    /// one: `operations` as the file writes them, and each grant as
    /// `(agent, operation, expiresAt)`.
    pub fn grant(&self, owner: &str, operations: &[Value], grants: &[(&str, &str, &str)]) {
        let grants: Vec<Value> = grants
            .iter()
            .map(|(agent, operation, expires_at)| {
                json!({"agent": agent, "operation": operation, "expiresAt": expires_at})
            })
            .collect();
        let file =
            json!({"version": 1, "owner": owner, "operations": operations, "grants": grants});
        self.write_grants(owner, &file.to_string());
    }

    /// Replace `owner`'s grants file with `text`.
    pub fn write_grants(&self, owner: &str, text: &str) {
        let path = self.grants_file(owner);
        let next = path.with_extension("next");
        fs::write(&next, text).expect("write the grants file");
        fs::rename(&next, &path).expect("publish the grants file");
    }

    fn grants_file(&self, owner: &str) -> PathBuf {
        self.path(&format!("grants-{owner}.json"))
    }

    /// Start `serve-user` for `owner` on `data`, with or without the Vault
    /// plugin. With it, the runtime follows `owner`'s grants file, which grants
    /// nothing until a test writes one.
    pub fn start(&self, owner: &str, data: &Path, with_vault: bool) -> Runtime {
        let credential = self.path(&format!("runtime-{owner}"));
        if !credential.join("credential.json").exists() {
            let (cert, key) = generate_user_runtime_cert(
                &format!("runtime-{owner}"),
                owner,
                300,
                &self.ca,
                &self.ca_key,
            )
            .expect("runtime credential");
            self.write_bundle(&credential, &format!("runtime-{owner}"), owner, &cert, &key);
        }
        let port = free_port();
        let log = self.path(&format!("serve-user-{owner}-{port}.log"));
        let out = File::create(&log).expect("runtime log");
        let mut command = Command::new(self.artifacts.join("nexusd-cluster"));
        command.arg("--data-dir").arg(data);
        if with_vault {
            if !self.grants_file(owner).exists() {
                self.grant(owner, &[], &[]);
            }
            command
                .arg("--plugin-dir")
                .arg(self.artifacts.join("plugins"));
        }
        command
            .args([
                "--bind-addr",
                &format!("127.0.0.1:{port}"),
                "serve-user",
                "--owner",
                owner,
            ])
            .arg("--credential")
            .arg(&credential)
            .arg("--crl-file")
            .arg(self.path("crl.pem"));
        if with_vault {
            command.arg("--vault-grants").arg(self.grants_file(owner));
        }
        command
            .env("RUST_LOG", LOG_FILTER)
            .env("NEXUS_DATA_DIR", self.path("unrelated-data"))
            .stdin(Stdio::null())
            .stdout(out.try_clone().expect("log handle"))
            .stderr(out);
        let mut runtime = Runtime {
            child: command.spawn().expect("launch serve-user"),
            port,
            log,
        };
        runtime.wait_ready();
        runtime
    }

    /// Mint a session agent `subject` for `owner` into `dir`, naming `owner`'s
    /// runtime as its server. Returns `dir`.
    pub fn agent(&self, dir: &Path, subject: &str, owner: &str, validity_secs: u64) -> PathBuf {
        let (cert, key) =
            generate_session_agent_cert(subject, owner, validity_secs, &self.ca, &self.ca_key)
                .expect("session agent credential");
        self.write_bundle(dir, subject, owner, &cert, &key);
        dir.to_path_buf()
    }

    /// Store `value` at `namespace`/`key` with the credential of `owner`'s
    /// runtime, the only one the Vault's own services answer: an RPC body,
    /// never a command line.
    pub fn seed(&self, runtime: &Runtime, owner: &str, namespace: &str, key: &str, value: &str) {
        let credential =
            AgentCredential::load(&self.path(&format!("runtime-{owner}"))).expect("runtime bundle");
        let client = NexusVfsClient::connect_tls(
            &runtime.endpoint(),
            credential.ca_pem,
            credential.cert_pem,
            credential.key_pem,
            &credential.server_name,
        )
        .expect("runtime connection");
        let _: proto::PutSecretResponse = vault_client::call(
            &client,
            "secret_put",
            &proto::PutSecretRequest {
                namespace: namespace.to_owned(),
                key: key.to_owned(),
                value: value.to_owned(),
                description: None,
            },
        )
        .expect("seed the canary");
    }

    /// A fresh scode home named `name`.
    pub fn home(&self, name: &str) -> Home {
        let dir = self.path(name);
        for sub in ["home", "config", "project"] {
            fs::create_dir_all(dir.join(sub)).expect("home directory");
        }
        Home { dir }
    }

    fn write_bundle(&self, dir: &Path, subject: &str, owner: &str, cert: &[u8], key: &[u8]) {
        fs::create_dir_all(dir).expect("bundle directory");
        let mut manifest = AgentCredential::for_bundle(subject);
        manifest.server_name = user_runtime_server_name(owner).expect("runtime server name");
        fs::write(dir.join(&manifest.ca), &self.ca).expect("CA");
        fs::write(dir.join(&manifest.cert), cert).expect("certificate");
        fs::write(dir.join(&manifest.key), key).expect("key");
        manifest.write_to(dir).expect("manifest");
    }
}

impl Runtime {
    pub fn endpoint(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    pub fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(90);
        while !self.log_text().contains(READY) {
            if let Some(status) = self.child.try_wait().expect("runtime status") {
                panic!("serve-user exited {status}: {}", self.log_text());
            }
            assert!(
                Instant::now() < deadline,
                "serve-user not ready: {}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Home {
    /// Write `vault` as this home's user-layer settings.
    pub fn configure(&self, vault: &Value) {
        fs::write(
            self.dir.join("config").join("settings.json"),
            json!({ "vault": vault }).to_string(),
        )
        .expect("user settings");
    }

    pub fn run(&self, tool: &str, input: &str) -> ToolRun {
        vault_tool::run(
            &self.dir.join("project"),
            &self.dir.join("home"),
            &self.dir.join("config"),
            tool,
            input,
        )
    }
}

/// A `vault` section that dials `owner`'s runtime at `endpoint` with the
/// bundle in `credentials`.
pub fn section(endpoint: &str, owner: &str, credentials: &Path) -> Value {
    json!({
        "endpoint": endpoint,
        "owner": owner,
        "credentialDir": credentials,
    })
}

/// The grants-file operation `id`: `POST <origin><path>` with the secret
/// `secret_ref` as its bearer credential, returning no part of the response.
pub fn operation(id: &str, secret_ref: &str, origin: &str, path: &str) -> Value {
    json!({
        "kind": "http", "id": id, "ref": secret_ref,
        "method": "POST", "origin": origin, "path": path,
        "header": "Authorization", "scheme": "Bearer", "redirect": "deny",
        "response": {"headers": [], "jsonFields": []}
    })
}

/// Record one case's observed result for the evidence report.
pub fn record(case: &str, observed: &Value) {
    if let Some(out) = std::env::var_os("SUDOCODE_VAULT_LIVE_EVIDENCE") {
        let out = PathBuf::from(out);
        fs::create_dir_all(&out).expect("evidence directory");
        fs::write(out.join(format!("{case}.json")), observed.to_string()).expect("evidence file");
    }
}

/// A random canary value, unique to this run.
pub fn canary() -> String {
    // The standard library keys each `RandomState` from the system's random
    // source, on every platform.
    let random = || RandomState::new().build_hasher().finish();
    format!("vault-live-canary-{:016x}{:016x}", random(), random())
}

/// Every process command line on this host that contains `needle`.
pub fn command_lines_containing(needle: &str) -> Vec<String> {
    let output = process_listing()
        .output()
        .expect("list process command lines");
    assert!(
        output.status.success(),
        "the process listing failed: {output:?}"
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(needle))
        .map(str::to_owned)
        .collect()
}

/// `ps`, whose report reads the same on Linux and macOS.
#[cfg(not(windows))]
fn process_listing() -> Command {
    let mut listing = Command::new("ps");
    listing.args(["-axww", "-o", "args="]);
    listing
}

/// Windows PowerShell's process inventory. It runs with its own modules: a
/// PowerShell 7 ancestor can leave its module path in the environment.
#[cfg(windows)]
fn process_listing() -> Command {
    let home = PathBuf::from(std::env::var_os("SystemRoot").expect("Windows sets SystemRoot"))
        .join("System32/WindowsPowerShell/v1.0");
    let mut listing = Command::new(home.join("powershell.exe"));
    listing
        .env("PSModulePath", home.join("Modules"))
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg("Get-CimInstance Win32_Process | ForEach-Object { $_.CommandLine }");
    listing
}

/// Every file under `dir` whose bytes contain `needle`.
pub fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if fs::read(&path).is_ok_and(|bytes| {
                bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes())
            }) {
                hits.push(path);
            }
        }
    }
    hits
}

/// An https endpoint on a loopback port nothing listens on.
pub fn closed_endpoint() -> String {
    format!("https://127.0.0.1:{}", free_port())
}

/// A loopback HTTP server standing in for an operation's target. It keeps
/// every request it reads, whole, and answers each as its [`Answer`] says.
pub struct Target {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
}

/// How a [`Target`] answers a request.
#[derive(Clone, Copy)]
pub enum Answer {
    /// `200` with an `X-Request-Id` header and a JSON body.
    Ok,
    /// As [`Answer::Ok`], and it returns the credential it was sent, in an
    /// `X-Echo` header and in the body's `token`.
    EchoCredential,
    /// Nothing: the request is read and its connection stays open.
    Never,
}

impl Target {
    pub fn start(answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the target");
        let origin = format!("http://{}", listener.local_addr().expect("target address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            let mut unanswered = Vec::new();
            for mut stream in listener.incoming().flatten() {
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                let reply = match answer {
                    Answer::Ok => Some(ok_response("", r#"{"ok":true,"id":"ch_1"}"#)),
                    Answer::EchoCredential => {
                        let token = credential(&request);
                        Some(ok_response(
                            &format!("X-Echo: {token}\r\n"),
                            &format!(r#"{{"ok":true,"token":"{token}"}}"#),
                        ))
                    }
                    Answer::Never => None,
                };
                seen.lock().expect("requests").push(request);
                match reply {
                    Some(reply) => {
                        let _ = stream.write_all(reply.as_bytes());
                    }
                    None => unanswered.push(stream),
                }
            }
        });
        Self { origin, requests }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Every request read so far.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }
}

/// One HTTP/1.1 request: its head and the body its `Content-Length` announces.
fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut more = |bytes: &mut Vec<u8>| match stream.read(&mut chunk) {
        Ok(read) if read > 0 => {
            bytes.extend_from_slice(&chunk[..read]);
            Some(())
        }
        _ => None,
    };
    let head = loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        more(&mut bytes)?;
    };
    let length: usize = String::from_utf8_lossy(&bytes[..head])
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    while bytes.len() < head + length {
        more(&mut bytes)?;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The credential in a request's `Authorization` header, after its scheme.
fn credential(request: &str) -> String {
    request
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization").then(|| {
                value
                    .trim()
                    .rsplit(' ')
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
        })
        .unwrap_or_default()
}

fn ok_response(headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Request-Id: req-7\r\n\
         {headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port()
}
