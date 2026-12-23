//! Effort choices shared by the CLI and Anthropic request builder.

pub const CLAUDE_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Claude 4.6 supports max but not xhigh. Unknown providers keep their own
/// effort vocabulary; these rules apply only to the Anthropic wire contract.
#[must_use]
pub fn claude_levels(model: &str) -> &'static [&'static str] {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if model.contains("opus-4-5") {
        &["low", "medium", "high"]
    } else if model.contains("opus-4-6") || model.contains("sonnet-4-6") {
        &["low", "medium", "high", "max"]
    } else if [
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-5",
        "haiku-5-5",
        "fable-5",
        "mythos-5",
        "mythos-preview",
    ]
    .iter()
    .any(|name| model.contains(name))
    {
        CLAUDE_LEVELS
    } else {
        &[]
    }
}

/// Resolve the effective API value without changing the user's preference
/// when switching to a model with a smaller effort ladder.
#[must_use]
pub fn claude_effort<'a>(model: &str, preference: Option<&'a str>) -> Option<&'a str> {
    let levels = claude_levels(model);
    if levels.is_empty() {
        return None;
    }
    let preference = preference.filter(|level| *level != "auto");
    match preference {
        Some("xhigh") if !levels.contains(&"xhigh") => Some("high"),
        Some(level) if levels.contains(&level) => Some(level),
        _ => {
            if let Some(defaults) = crate::claude_defaults(model) {
                return Some(defaults.effort);
            }
            let model = model.to_ascii_lowercase();
            Some(
                if model.contains("opus-5-5") || model.contains("haiku-5-5") {
                    "medium"
                } else {
                    "high"
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{claude_effort, claude_levels, CLAUDE_LEVELS};

    #[test]
    fn defaults_do_not_override_an_explicit_choice_or_match_provider_names() {
        for id in [
            "claude-opus-5-6",
            "vendor/CLAUDE-SONNET-5-6",
            "opus-4-5/claude-opus-5-6",
        ] {
            assert_eq!(claude_effort(id, None), Some("medium"));
            assert_eq!(claude_effort(id, Some("auto")), Some("medium"));
            assert_eq!(claude_levels(id), CLAUDE_LEVELS);
            for level in CLAUDE_LEVELS {
                assert_eq!(claude_effort(id, Some(*level)), Some(*level));
            }
        }
        assert_eq!(claude_effort("claude-opus-5-6/other", None), None);
        assert_eq!(
            claude_effort("claude-opus-4-6", Some("xhigh")),
            Some("high")
        );
        assert_eq!(claude_effort("claude-opus-5-5", None), Some("medium"));
        assert_eq!(claude_effort("claude-sonnet-5-5", None), Some("high"));
    }
}
