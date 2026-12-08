use std::{collections::HashSet, env, fs, path::PathBuf};

use crate::{Result, collect_files_with_extension};

pub(super) const GEMINI_DATA_DIR_ENV: &str = "GEMINI_DATA_DIR";
pub(super) const GEMINI_CLI_HOME_ENV: &str = "GEMINI_CLI_HOME";

fn push_unique_dir(paths: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if !path.is_dir() {
        return;
    }
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if seen.insert(key) {
        paths.push(path);
    }
}

/// Existing Gemini CLI session directories, for discovery and `turbotokens doctor`.
pub fn data_dirs() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(env_paths) = env::var(GEMINI_DATA_DIR_ENV) {
        for raw in env_paths
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            push_unique_dir(&mut paths, &mut seen, PathBuf::from(raw));
        }
        return paths;
    }

    if let Ok(cli_home) = env::var(GEMINI_CLI_HOME_ENV) {
        let trimmed = cli_home.trim();
        if !trimmed.is_empty() {
            let cli_home = PathBuf::from(trimmed);
            let nested = cli_home.join(".gemini").join("tmp");
            if nested.is_dir() {
                push_unique_dir(&mut paths, &mut seen, nested);
            } else {
                push_unique_dir(&mut paths, &mut seen, cli_home.join("tmp"));
            }
        }
    }

    if let Some(home) = crate::home::home_dir() {
        push_unique_dir(&mut paths, &mut seen, home.join(".gemini").join("tmp"));
    }
    paths
}

fn paths() -> Result<Vec<PathBuf>> {
    Ok(data_dirs())
}

pub(super) fn discover_log_files() -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths()? {
        collect_files_with_extension(&path, "json", &mut files);
        collect_files_with_extension(&path, "jsonl", &mut files);
    }
    files.sort();
    files.dedup();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};

    #[test]
    fn discovers_json_and_jsonl_logs() {
        let fixture = fs_fixture!({
            "chats/a.json": "{}",
            "chats/b.jsonl": "{}\n",
            "chats/ignore.txt": "no",
        });
        let _env_guard = super::super::GeminiDataDirEnvGuard::set(fixture.root());
        let files = discover_log_files().unwrap();

        assert_eq!(
            files,
            vec![fixture.path("chats/a.json"), fixture.path("chats/b.jsonl")]
        );
    }

    #[test]
    fn antigravity_override_does_not_replace_gemini_discovery() {
        let fixture = fs_fixture!({
            "gemini/chats/a.json": "{}",
            "antigravity/conversations/a.db": "not a Gemini log",
        });
        let _guard = EnvVarsGuard::set_many([
            (
                GEMINI_DATA_DIR_ENV,
                Some(OsString::from(fixture.path("gemini"))),
            ),
            (
                "ANTIGRAVITY_DATA_DIR",
                Some(OsString::from(fixture.path("antigravity"))),
            ),
        ]);

        let files = discover_log_files().unwrap();

        assert_eq!(files, vec![fixture.path("gemini/chats/a.json")]);
    }

    #[test]
    fn discovers_logs_from_gemini_cli_home_alongside_default_home() {
        let fixture = fs_fixture!({
            "cli-home/.gemini/tmp/a/chats/nested.json": "{}",
            "cli-home/tmp/b/chats/direct.jsonl": "{}\n",
            "home/.gemini/tmp/c/chats/default.json": "{}",
        });
        let _guard = EnvVarsGuard::set_many([
            (GEMINI_DATA_DIR_ENV, None),
            (
                GEMINI_CLI_HOME_ENV,
                Some(OsString::from(fixture.path("cli-home"))),
            ),
            ("HOME", Some(OsString::from(fixture.path("home")))),
            ("USERPROFILE", Some(OsString::from(fixture.path("home")))),
        ]);

        let files = discover_log_files().unwrap();

        assert_eq!(
            files,
            vec![
                fixture.path("cli-home/.gemini/tmp/a/chats/nested.json"),
                fixture.path("home/.gemini/tmp/c/chats/default.json"),
            ]
        );
    }

    #[test]
    fn falls_back_to_gemini_cli_home_direct_tmp_when_dot_gemini_is_absent() {
        let fixture = fs_fixture!({
            "cli-home/tmp/b/chats/direct.jsonl": "{}\n",
            "home/.gemini/tmp/c/chats/default.json": "{}",
        });
        let _guard = EnvVarsGuard::set_many([
            (GEMINI_DATA_DIR_ENV, None),
            (
                GEMINI_CLI_HOME_ENV,
                Some(OsString::from(fixture.path("cli-home"))),
            ),
            ("HOME", Some(OsString::from(fixture.path("home")))),
            ("USERPROFILE", Some(OsString::from(fixture.path("home")))),
        ]);

        let files = discover_log_files().unwrap();

        assert_eq!(
            files,
            vec![
                fixture.path("cli-home/tmp/b/chats/direct.jsonl"),
                fixture.path("home/.gemini/tmp/c/chats/default.json"),
            ]
        );
    }
}
