//! Presentation only. Neither local paths, tool inputs, nor stored history are
//! changed. In particular this module must never select a permission target.
use regex::{Captures, Regex};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

// A client might load a session saved under a different profile. Recognize
// standard layouts as well as redirected home directories on this host.
static PROFILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?P<boundary>^|[\s"'\x60=:(\[{])"#,
        r#"(?i:(?:[a-z]:[\\/]+users[\\/]+|/(?:[a-z]/)?users/|/home/))"#,
        r#"[^\\/\s"'\x60<>:,;)}\]]+(?:(?: [^\\/\s"'\x60<>:,;)}\]]+){0,3}(?P<slash>[\\/]+))?"#,
    ))
    .expect("valid profile pattern")
});

pub(crate) fn personal_path(path: &Path) -> bool {
    crate::user_paths::home_dir()
        .filter(|home| home.parent().is_some())
        .is_some_and(|home| path.starts_with(home))
        || PROFILE
            .find(&path.to_string_lossy())
            .is_some_and(|m| m.start() == 0)
}

fn mask_profiles(text: &str) -> std::borrow::Cow<'_, str> {
    PROFILE.replace_all(text, "$boundary[redacted-home]$slash")
}

// Only change generated labels, never the path passed to the file backend.
// Use the same workspace-relative spelling that local file tools accept.
pub(crate) fn memory_label(path: &Path, workspace: Option<&Path>) -> PathBuf {
    let Some(workspace) = workspace.filter(|_| personal_path(path)) else {
        return path.to_owned();
    };
    if let Some(home) = crate::user_paths::home_dir() {
        // The read-only legacy directory embeds a second copy of the full
        // workspace path in its slug. Never display it as a write target.
        if let Ok(legacy) = path.strip_prefix(home.join(".scode/projects")) {
            let mut components = legacy.components();
            let _ = components.next();
            return Path::new("[legacy read-only]").join(components.as_path());
        }
    }
    for (depth, ancestor) in workspace.ancestors().enumerate() {
        if let Ok(suffix) = path.strip_prefix(ancestor) {
            if personal_path(ancestor) || depth == 0 {
                let mut relative = PathBuf::from(".");
                for _ in 0..depth {
                    relative.push("..");
                }
                relative.push(suffix);
                return relative;
            }
            break;
        }
    }
    if let Some(home) = crate::user_paths::home_dir() {
        if let Ok(suffix) = path.strip_prefix(home) {
            return Path::new("~").join(suffix);
        }
    }
    PathBuf::from(mask_profiles(&path.to_string_lossy()).into_owned())
}

// Keep matches bounded and replace complete values only in model-facing text.
// Never apply this to protocol IDs, signed thinking or permission checks.
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?P<credential>\b(?:sk-(?:ant-)?[a-zA-Z0-9_-]{20,}|gh[pousr]_[a-zA-Z0-9]{20,}|github_pat_[a-zA-Z0-9_]{20,}|(?i:bearer)[ \t]+[a-zA-Z0-9._~+/-]{16,}=*))",
        r"|\b(?P<email>[a-zA-Z0-9_.%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,})\b",
        r"|(?P<phone>\+[1-9](?:[ .-]?[0-9]){9,14})\b",
    ))
    .expect("valid sensitive output pattern")
});

/// Prepare tool documentation, result text or auto-memory for the provider. Retain originals
/// for the operator, replay and undo. This is deliberately not general PII
/// recognition: names and ambiguous digit sequences require more context.
#[must_use]
pub fn model_context_text(output: &str) -> std::borrow::Cow<'_, str> {
    let text = mask_profiles(output);
    let filtered = SENSITIVE.replace_all(&text, |m: &Captures<'_>| {
        if m.name("email").is_some() {
            "[redacted-email]"
        } else if m.name("phone").is_some() {
            "[redacted-phone]"
        } else {
            "[redacted-credential]"
        }
    });
    match filtered {
        std::borrow::Cow::Owned(value) => std::borrow::Cow::Owned(value),
        std::borrow::Cow::Borrowed(_) => text,
    }
}
