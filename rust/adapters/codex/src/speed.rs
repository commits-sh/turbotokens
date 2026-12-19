use std::{
    fs,
    path::{Path, PathBuf},
};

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
    // A single home can still apply its default at report time. Multiple
    // homes need to price their turns before the usage is combined.
    matches!(paths::codex_home_paths().as_deref(), Ok([home]) if is_fast_home(home))
}

fn is_fast_home(home: &Path) -> bool {
    fs::read_to_string(home.join("config.toml"))
        .ok()
        .is_some_and(|content| codex_config_requests_fast_service_tier(&content))
}

#[derive(Default)]
pub(super) struct HomeTiers(crate::fast::FxHashMap<PathBuf, CodexServiceTier>);

impl HomeTiers {
    pub(super) fn load() -> Self {
        Self::from_homes(paths::codex_home_paths().unwrap_or_default())
    }

    pub(super) fn from_homes(homes: Vec<PathBuf>) -> Self {
        if homes.len() < 2 {
            return Self::default();
        }
        let mut tiers = Self::default();
        for home in homes {
            let tier = if is_fast_home(&home) {
                CodexServiceTier::HomeFast
            } else {
                CodexServiceTier::HomeStandard
            };
            tiers.0.insert(home, tier);
        }
        tiers
    }

    pub(super) fn for_directory(&self, dir: &Path) -> Option<CodexServiceTier> {
        if self.0.is_empty() {
            return None;
        }
        // Discovery also supports a home containing rollouts directly.
        self.0
            .get(dir)
            .or_else(|| self.0.get(dir.parent()?))
            .copied()
    }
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
