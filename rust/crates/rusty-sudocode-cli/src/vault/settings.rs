//! The `vault` settings section: where the owner's runtime is and which
//! credential dials it. It is read only from user settings and parsed
//! strictly, so each refusal names the file and the field at fault.

use std::io;
use std::path::{Path, PathBuf};

use lib::transport_primitives::user_runtime_server_name;
use reqwest::Url;
use runtime::{ConfigLoader, ConfigSource};
use serde::Deserialize;
use serde_json::Value;

use super::Refusal;

/// Validated settings.
pub(super) struct VaultSettings {
    pub(super) endpoint: String,
    pub(super) owner: String,
    pub(super) credential_dir: PathBuf,
}

pub(super) enum SettingsError {
    NotConfigured { settings: PathBuf },
    ProjectConfigRefused { path: PathBuf },
    UserConfigInWorkspace { path: PathBuf },
    Invalid(String),
}

impl From<SettingsError> for Refusal {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::NotConfigured { settings } => Refusal::new(
                "not_configured",
                format!(
                    "Vault is not configured: add a `vault` section to user settings ({})",
                    settings.display()
                ),
            ),
            SettingsError::ProjectConfigRefused { path } => Refusal::new(
                "project_config_refused",
                format!(
                    "`vault` is read only from user settings; remove it from {}",
                    path.display()
                ),
            ),
            SettingsError::UserConfigInWorkspace { path } => Refusal::new(
                "project_config_refused",
                format!(
                    "`vault` is read only from user settings outside the workspace, where \
                     tools cannot rewrite them; {} is inside it. Start scode in a directory \
                     that does not contain it",
                    path.display()
                ),
            ),
            SettingsError::Invalid(message) => Refusal::new("invalid_settings", message),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawVault {
    endpoint: String,
    owner: String,
    credential_dir: String,
}

/// Load the `vault` section for `cwd` from the settings files scode discovers
/// there. A project or local file that carries one is refused by path, and so
/// is a user file inside the workspace (scode run in the directory holding the
/// config home), since workspace tools can rewrite it. Between user files, the
/// later one wins, as in the merged configuration. Files are read directly
/// rather than through `ConfigLoader::load`, which reports warnings on stderr.
pub(super) fn load(cwd: &Path) -> Result<VaultSettings, SettingsError> {
    let loader = ConfigLoader::default_for(cwd);
    let entries = loader.discover();
    let user_files: Vec<&Path> = entries
        .iter()
        .filter(|entry| entry.source == ConfigSource::User)
        .map(|entry| entry.path.as_path())
        .collect();
    for entry in &entries {
        if !user_files.contains(&entry.path.as_path()) && vault_section(&entry.path)?.is_some() {
            return Err(SettingsError::ProjectConfigRefused {
                path: entry.path.clone(),
            });
        }
    }
    let mut section = None;
    for path in user_files {
        if let Some(value) = vault_section(path)? {
            if in_workspace(cwd, path) {
                return Err(SettingsError::UserConfigInWorkspace {
                    path: path.to_path_buf(),
                });
            }
            section = Some((path, value));
        }
    }
    let Some((path, value)) = section else {
        return Err(SettingsError::NotConfigured {
            settings: loader.config_home().join("settings.json"),
        });
    };
    serde_json::from_value(value)
        .map_err(|error| error.to_string())
        .and_then(validate)
        .map_err(|message| SettingsError::Invalid(format!("{}: vault: {message}", path.display())))
}

/// Whether `path` lies inside the workspace `cwd`, where workspace-write tools
/// can rewrite it. A path that cannot be resolved counts as inside.
fn in_workspace(cwd: &Path, path: &Path) -> bool {
    match (std::fs::canonicalize(cwd), std::fs::canonicalize(path)) {
        (Ok(workspace), Ok(path)) => path.starts_with(workspace),
        _ => true,
    }
}

fn vault_section(path: &Path) -> Result<Option<Value>, SettingsError> {
    let unreadable = |error: String| SettingsError::Invalid(format!("{}: {error}", path.display()));
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error.to_string())),
    };
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(text).map_err(|error| unreadable(error.to_string()))? {
        Value::Object(mut root) => Ok(root.remove("vault")),
        _ => Ok(None),
    }
}

fn validate(raw: RawVault) -> Result<VaultSettings, String> {
    Ok(VaultSettings {
        endpoint: endpoint(raw.endpoint)?,
        owner: owner(raw.owner)?,
        credential_dir: credential_dir(raw.credential_dir)?,
    })
}

fn endpoint(raw: String) -> Result<String, String> {
    match Url::parse(&raw) {
        Ok(url)
            if url.scheme() == "https" && url.host_str().is_some_and(|host| !host.is_empty()) =>
        {
            Ok(raw)
        }
        _ => Err("endpoint must be an https URL with a host".into()),
    }
}

fn owner(raw: String) -> Result<String, String> {
    if raw.is_empty() {
        return Err("owner must not be empty".into());
    }
    user_runtime_server_name(&raw).map_err(|error| format!("owner is not accepted: {error}"))?;
    Ok(raw)
}

fn credential_dir(raw: String) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err("credentialDir must be an absolute path".into())
    }
}
