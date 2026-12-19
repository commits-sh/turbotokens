use std::fs;

use crate::{CodexServiceTier, cli::CodexSpeed};

use super::paths;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexSpeedPolicy {
    Auto(CodexServiceTier),
    Forced(CodexServiceTier),
}

impl From<CodexSpeed> for CodexSpeedPolicy {
    fn from(speed: CodexSpeed) -> Self {
        match speed {
            CodexSpeed::Auto => Self::Auto(CodexServiceTier::Standard),
            CodexSpeed::Standard => Self::Forced(CodexServiceTier::Standard),
            CodexSpeed::Fast => Self::Forced(CodexServiceTier::Fast),
        }
    }
}

pub fn resolve_codex_speed(requested: CodexSpeed) -> CodexSpeedPolicy {
    match requested {
        CodexSpeed::Auto => {
            if detect_codex_fast_service_tier() {
                CodexSpeedPolicy::Auto(CodexServiceTier::Fast)
            } else {
                CodexSpeedPolicy::Auto(CodexServiceTier::Standard)
            }
        }
        CodexSpeed::Standard => CodexSpeedPolicy::Forced(CodexServiceTier::Standard),
        CodexSpeed::Fast => CodexSpeedPolicy::Forced(CodexServiceTier::Fast),
    }
}

fn detect_codex_fast_service_tier() -> bool {
    codex_home_paths().iter().any(|path| {
        fs::read_to_string(path.join("config.toml"))
            .ok()
            .is_some_and(|content| codex_config_requests_fast_service_tier(&content))
    })
}

fn codex_home_paths() -> Vec<std::path::PathBuf> {
    paths::codex_home_paths().unwrap_or_default()
}

fn codex_config_requests_fast_service_tier(content: &str) -> bool {
    // Only the root default applies to unclassified usage. A saved profile
    // or a line inside multiline instructions need not describe this run.
    #[derive(serde::Deserialize)]
    struct Defaults {
        service_tier: Option<String>,
    }

    let Ok(defaults) = toml::from_str::<Defaults>(content) else {
        return false;
    };
    matches!(defaults.service_tier.as_deref(), Some("fast" | "priority"))
}

#[cfg(test)]
mod tests {
    use super::codex_config_requests_fast_service_tier;

    #[test]
    fn detects_explicit_fast_service_tier_values() {
        assert!(codex_config_requests_fast_service_tier(
            r#"service_tier = "fast""#,
        ));
        assert!(codex_config_requests_fast_service_tier(
            r#"service_tier = 'priority' # use higher tier"#,
        ));
    }

    #[test]
    fn only_a_top_level_string_can_request_the_fast_fallback() {
        for config in [
            "[profiles.example]\nservice_tier = 'priority'",
            "service_tier = 'standard'\n[profiles.demo]\nservice_tier = 'fast'",
            "[[tools]]\nservice_tier = 'priority'",
            "instructions = '''\nservice_tier = 'fast'\n'''",
            "service_tier = 'priority",
            "service_tier = fast",
            "service_tier = ['priority']",
        ] {
            assert!(!codex_config_requests_fast_service_tier(config), "{config}");
        }
        for config in [
            "\"service_tier\" = 'priority'",
            "'service_tier' = \"fast\"",
            "instructions = '''\n[profiles.example]\n'''\nservice_tier = 'priority'",
            "service_tier = 'fast'\n[profiles.example]\nservice_tier = 'default'",
        ] {
            assert!(codex_config_requests_fast_service_tier(config), "{config}");
        }
    }

    #[test]
    fn ignores_unrelated_or_substring_service_tier_values() {
        assert!(!codex_config_requests_fast_service_tier(
            r#"service_tier_override = "fast""#,
        ));
        assert!(!codex_config_requests_fast_service_tier(
            r#"service_tier = "breakfast""#,
        ));
        assert!(!codex_config_requests_fast_service_tier(
            r#"service_tier = "standard""#,
        ));
    }
}
