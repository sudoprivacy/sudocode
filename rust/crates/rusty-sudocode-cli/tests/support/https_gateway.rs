//! A local TLS gateway for PTY tests. CONNECT mode gives the CLI a trusted
//! HTTPS test authority without resolving or dialing the authority's hostname.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use serde_json::Value;

use super::common;

pub struct HttpsGateway {
    child: Child,
    pub ca: PathBuf,
    pub port: u16,
}

impl HttpsGateway {
    pub fn start(env: &common::TestEnv, backend: &str, connect_host: Option<&str>) -> Self {
        let root = env.workspace_root();
        let (ca, certificate, key) = write_certificates(root, connect_host.unwrap_or("localhost"));
        let ready = root.join("tls-ready.json");
        let mut command = Command::new(common::resolve_python());
        command
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/https_gateway.py"))
            .args([certificate.as_os_str(), key.as_os_str()])
            .arg(backend)
            .arg(&ready);
        if let Some(host) = connect_host {
            command.arg(format!("{host}:443"));
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start local HTTPS gateway");
        // Own the child before readiness assertions so failure also closes it.
        let mut gateway = Self { child, ca, port: 0 };
        let deadline = Instant::now() + env.timeout();
        loop {
            if let Ok(bytes) = std::fs::read(&ready) {
                if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                    gateway.port = u16::try_from(value["port"].as_u64().unwrap()).unwrap();
                    return gateway;
                }
            }
            assert!(
                gateway.child.try_wait().unwrap().is_none(),
                "HTTPS gateway exited before readiness"
            );
            assert!(
                Instant::now() < deadline,
                "HTTPS gateway did not become ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl Drop for HttpsGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_certificates(root: &Path, host: &str) -> (PathBuf, PathBuf, PathBuf) {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "SudoCode fixture CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().unwrap();
    let ca = params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(params, ca_key);
    let mut leaf = CertificateParams::new(vec![host.into()]).unwrap();
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().unwrap();
    let leaf = leaf.signed_by(&key, &issuer).unwrap();
    let paths = (
        root.join("ca.pem"),
        root.join("server.pem"),
        root.join("server-key.pem"),
    );
    std::fs::write(&paths.0, ca.pem()).unwrap();
    std::fs::write(&paths.1, leaf.pem()).unwrap();
    std::fs::write(&paths.2, key.serialize_pem()).unwrap();
    paths
}
