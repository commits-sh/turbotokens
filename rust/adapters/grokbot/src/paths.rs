use std::{env, path::PathBuf};

/// Exactly one explicit snapshot. Summing successive exports would duplicate
/// their overlapping date ranges. No scanning downloads or browser state.
pub fn export_path() -> Option<PathBuf> {
    env::var_os("GROK_BOT_USAGE_CSV")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn has_data() -> bool {
    export_path().is_some_and(|p| p.is_file())
}
