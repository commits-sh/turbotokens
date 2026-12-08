use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
};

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
        } else if (relative != "Library/Application Support/Antigravity"
            || root.join("brain").is_dir())
            && root.is_dir()
        {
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

fn brain_dir_for_root(root: PathBuf) -> Option<PathBuf> {
    if root.file_name() == Some(std::ffi::OsStr::new("brain")) {
        return root.is_dir().then_some(root);
    }
    if root.file_name() == Some(std::ffi::OsStr::new("conversations")) {
        let sibling = root.parent()?.join("brain");
        return sibling.is_dir().then_some(sibling);
    }
    let nested = root.join("brain");
    nested.is_dir().then_some(nested)
}

/// Discovers Antigravity `brain/<session_id>/.system_generated/logs/transcript.jsonl`
/// files across all configured or default Antigravity roots.
pub(super) fn transcript_paths() -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut seen_brains = HashSet::new();
    let mut seen_files = HashSet::new();
    let candidate_roots: Vec<PathBuf> = if let Some(roots) = env_roots() {
        roots
    } else {
        default_roots()
    };
    for brain_dir in candidate_roots.into_iter().filter_map(brain_dir_for_root) {
        let canonical_brain = fs::canonicalize(&brain_dir).unwrap_or_else(|_| brain_dir.clone());
        if !seen_brains.insert(canonical_brain) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let session_dir = entry.path();
            if !session_dir.is_dir() {
                continue;
            }
            let transcript = session_dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript.is_file() {
                continue;
            }
            let canonical_file =
                fs::canonicalize(&transcript).unwrap_or_else(|_| transcript.clone());
            if seen_files.insert(canonical_file) {
                paths.push(transcript);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

pub(super) fn transcript_session_id(path: &Path) -> String {
    if let Some(logs_dir) = path.parent()
        && logs_dir.file_name() == Some(std::ffi::OsStr::new("logs"))
        && let Some(sys_dir) = logs_dir.parent()
        && sys_dir.file_name() == Some(std::ffi::OsStr::new(".system_generated"))
        && let Some(session_dir) = sys_dir.parent()
        && let Some(name) = session_dir.file_name().and_then(|name| name.to_str())
        && !name.is_empty()
    {
        return name.to_string();
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

pub(super) fn sibling_db_path_for_transcript(path: &Path) -> Option<PathBuf> {
    let logs_dir = path.parent()?;
    if logs_dir.file_name() != Some(std::ffi::OsStr::new("logs")) {
        return None;
    }
    let sys_dir = logs_dir.parent()?;
    if sys_dir.file_name() != Some(std::ffi::OsStr::new(".system_generated")) {
        return None;
    }
    let session_dir = sys_dir.parent()?;
    let session_id = session_dir.file_name()?.to_str()?;
    let brain_dir = session_dir.parent()?;
    if brain_dir.file_name() != Some(std::ffi::OsStr::new("brain")) {
        return None;
    }
    let root = brain_dir.parent()?;
    let candidate = root.join("conversations").join(format!("{session_id}.db"));
    candidate.is_file().then_some(candidate)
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

    #[test]
    fn discovers_brain_transcripts_across_roots_and_resolves_session_id() {
        let fixture = fs_fixture!({
            ".gemini/antigravity/brain/session-a/.system_generated/logs/transcript.jsonl": "{}\n",
            ".gemini/antigravity-cli/brain/session-b/.system_generated/logs/transcript.jsonl": "{}\n",
            ".gemini/antigravity-cli/conversations/session-b.db": "",
        });
        let _guard = EnvVarsGuard::set_many([
            (ANTIGRAVITY_DATA_DIR_ENV, None),
            ("HOME", Some(OsString::from(fixture.root()))),
            ("USERPROFILE", Some(OsString::from(fixture.root()))),
        ]);

        let transcripts = transcript_paths().unwrap();

        assert_eq!(
            transcripts,
            vec![
                fixture.path(
                    ".gemini/antigravity/brain/session-a/.system_generated/logs/transcript.jsonl"
                ),
                fixture.path(
                    ".gemini/antigravity-cli/brain/session-b/.system_generated/logs/transcript.jsonl"
                ),
            ]
        );
        assert_eq!(transcript_session_id(&transcripts[0]), "session-a");
        assert_eq!(transcript_session_id(&transcripts[1]), "session-b");
        assert_eq!(sibling_db_path_for_transcript(&transcripts[0]), None);
        assert_eq!(
            sibling_db_path_for_transcript(&transcripts[1]),
            Some(fixture.path(".gemini/antigravity-cli/conversations/session-b.db"))
        );
    }
}
