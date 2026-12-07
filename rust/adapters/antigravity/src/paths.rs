use std::{collections::HashSet, env, fs, path::PathBuf};

use turbotokens_adapter_common::collect_files_with_extension;

use crate::Result;

pub(super) const ANTIGRAVITY_DATA_DIR_ENV: &str = "ANTIGRAVITY_DATA_DIR";

const DEFAULT_ANTIGRAVITY_ROOTS: [&str; 7] = [
    ".gemini/antigravity",
    ".gemini/antigravity-cli",
    ".gemini/antigravity-ide",
    ".gemini/antigravity-backup",
    ".config/antigravity",
    ".antigravity",
    "Library/Application Support/Antigravity",
];

fn env_roots() -> Option<Vec<PathBuf>> {
    let value = env::var(ANTIGRAVITY_DATA_DIR_ENV).ok()?;
    Some(
        value
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect(),
    )
}

fn default_roots() -> Vec<PathBuf> {
    crate::home::home_dir()
        .into_iter()
        .flat_map(|home| {
            DEFAULT_ANTIGRAVITY_ROOTS
                .into_iter()
                .map(move |root| home.join(root))
        })
        .collect()
}

fn conversation_dir(root: PathBuf) -> PathBuf {
    let nested = root.join("conversations");
    if nested.is_dir() { nested } else { root }
}

/// Existing Antigravity data roots, for diagnostics such as `turbotokens doctor`.
pub fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    if let Some(roots) = env_roots() {
        for root in roots.into_iter().map(conversation_dir) {
            if root.is_dir() {
                let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
                if seen.insert(canonical) {
                    dirs.push(root);
                }
            }
        }
        return dirs;
    }

    for (relative, root) in DEFAULT_ANTIGRAVITY_ROOTS.into_iter().zip(default_roots()) {
        let conversations = root.join("conversations");
        let candidate = if conversations.is_dir() {
            Some(conversations)
        } else if relative != "Library/Application Support/Antigravity" && root.is_dir() {
            Some(root)
        } else {
            None
        };
        if let Some(dir) = candidate {
            let canonical = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if seen.insert(canonical) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

pub(super) fn conversation_db_paths() -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let scan_dirs: Vec<PathBuf> = if let Some(roots) = env_roots() {
        roots.into_iter().map(conversation_dir).collect()
    } else {
        // Default roots store conversation databases under `<root>/conversations/`.
        // Requiring that subdirectory avoids walking unrelated SQLite files such
        // as `conversation_summaries.db` or Electron caches in Application Support.
        default_roots()
            .into_iter()
            .map(|root| root.join("conversations"))
            .filter(|dir| dir.is_dir())
            .collect()
    };
    for root in scan_dirs {
        let mut files = Vec::new();
        collect_files_with_extension(&root, "db", &mut files);
        for path in files {
            let canonical_path = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.insert(canonical_path) {
                paths.push(path);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};

    use super::*;

    #[test]
    fn discovers_databases_from_independent_roots() {
        let fixture = fs_fixture!({
            ".gemini/antigravity/conversations/ide.db": "",
            ".gemini/antigravity-cli/conversations/cli.db": "",
            ".gemini/antigravity-ide/conversations/ide-alt.db": "",
            ".gemini/antigravity-backup/conversations/backup.db": "",
            ".config/antigravity/conversations/config.db": "",
        });
        let _guard = EnvVarsGuard::set_many([
            (ANTIGRAVITY_DATA_DIR_ENV, None),
            ("HOME", Some(OsString::from(fixture.root()))),
            ("USERPROFILE", Some(OsString::from(fixture.root()))),
        ]);

        let paths = conversation_db_paths().unwrap();

        assert_eq!(paths.len(), 5);
        assert!(paths.iter().all(|path| path.extension().unwrap() == "db"));
    }

    #[test]
    fn accepts_conversation_directory_and_parent_directory_overrides() {
        let fixture = fs_fixture!({
            "parent/conversations/parent.db": "",
            "direct/conversation.db": "",
        });
        let override_value = format!(
            "{},{}",
            fixture.path("parent").display(),
            fixture.path("direct").display()
        );
        let _guard = EnvVarsGuard::set_many([(
            ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(override_value)),
        )]);

        let paths = conversation_db_paths().unwrap();

        assert_eq!(
            paths,
            vec![
                fixture.path("direct/conversation.db"),
                fixture.path("parent/conversations/parent.db"),
            ]
        );
    }

    #[test]
    fn deduplicates_canonicalized_override_aliases() {
        let fixture = fs_fixture!({
            "conversations/session.db": "",
        });
        let override_value = format!(
            "{},{}",
            fixture.root().display(),
            fixture.path("conversations/..").display()
        );
        let _guard = EnvVarsGuard::set_many([(
            ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(override_value)),
        )]);

        assert_eq!(
            conversation_db_paths().unwrap(),
            vec![fixture.path("conversations/session.db")]
        );
    }

    #[test]
    fn discovers_dot_antigravity_and_macos_app_support_conversations_only() {
        let fixture = fs_fixture!({
            ".antigravity/conversations/dot.db": "",
            "Library/Application Support/Antigravity/conversations/app.db": "",
            "Library/Application Support/Antigravity/Cache/unrelated.db": "",
            ".gemini/antigravity-cli/conversation_summaries.db": "",
        });
        let _guard = EnvVarsGuard::set_many([
            (ANTIGRAVITY_DATA_DIR_ENV, None),
            ("HOME", Some(OsString::from(fixture.root()))),
            ("USERPROFILE", Some(OsString::from(fixture.root()))),
        ]);

        let paths = conversation_db_paths().unwrap();

        assert_eq!(
            paths,
            vec![
                fixture.path(".antigravity/conversations/dot.db"),
                fixture.path("Library/Application Support/Antigravity/conversations/app.db"),
            ]
        );
    }
}
