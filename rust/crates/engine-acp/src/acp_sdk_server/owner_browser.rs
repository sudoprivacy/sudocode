//! A browser bearer belongs to one local execution. ACP mailboxes can have
//! durable transcripts, so only its SHA-256 digest crosses the transport.
use std::collections::BTreeMap;

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{
    AcpError, ConfigSource, McpRemoteServerConfig, McpServerConfig, ScopedMcpServerConfig,
};

pub(super) struct OwnerBrowser {
    sid: String,
    port: u16,
    token: String,
}

impl OwnerBrowser {
    pub fn negotiate(
        client: Option<&Map<String, Value>>,
        reply: &mut Map<String, Value>,
    ) -> Option<Self> {
        let offer = client?.get("sudocode")?.get("ownerBrowser")?;
        if offer.get("version")?.as_u64()? != 1 {
            return None;
        }
        let sid = offer.get("sessionId")?.as_str()?;
        let port = u16::try_from(offer.get("port")?.as_u64()?).ok()?;
        if port < 1024 || sid.is_empty() || sid.len() > 256 {
            return None;
        }
        let mut entropy = [0_u8; 32];
        getrandom::getrandom(&mut entropy).ok()?;
        let token = BASE64URL_NOPAD.encode(&entropy);
        let digest = HEXLOWER.encode(&Sha256::digest(token.as_bytes()));
        reply.get_mut("sudocode")?["ownerBrowser"] = json!({"version": 1, "tokenSha256": digest});
        Some(Self {
            sid: sid.to_owned(),
            port,
            token,
        })
    }

    pub fn install(
        self,
        sid: &str,
        servers: &mut BTreeMap<String, ScopedMcpServerConfig>,
    ) -> Result<(), AcpError> {
        if self.sid != sid || servers.contains_key("browser") {
            return Err(AcpError::invalid_params(
                "browser requires the original session and an unclaimed server name",
            ));
        }
        servers.insert(
            "browser".to_owned(),
            ScopedMcpServerConfig {
                scope: ConfigSource::Local,
                config: McpServerConfig::Http(McpRemoteServerConfig {
                    url: format!("http://127.0.0.1:{}/v1/engine/mcp", self.port),
                    headers: BTreeMap::from([(
                        "Authorization".to_owned(),
                        format!("Bearer {}", self.token),
                    )]),
                    headers_helper: None,
                    oauth: None,
                }),
            },
        );
        Ok(())
    }
}
