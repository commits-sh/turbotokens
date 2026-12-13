//! T3 owns the link to a native thread. The provider owns its token counts.
//! Read no messages, tool results, working directories or provider credentials.
use sqlite::{Connection, OpenFlags, State};
use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
};
use turbotokens_core::{Result, cli_error, home::home_dir, path_utils::expand_home_path};

#[derive(Default)]
pub(super) struct Links {
    pub claude: HashSet<String>,
    pub codex: HashSet<String>,
}

fn configured(key: &str) -> Option<PathBuf> {
    env::var(key)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| expand_home_path(&v))
}

pub(super) fn state_file() -> Result<PathBuf> {
    configured("T3CODE_STATE_DB").or_else(|| {
        configured("T3CODE_HOME").or_else(||home_dir().map(|p|p.join(".t3")))
            .map(|p|p.join("userdata/statev2.sqlite"))
    }).filter(|p|p.is_file()).ok_or_else(||cli_error(
        "T3 Code v2 state database unavailable. Set T3CODE_STATE_DB to a local statev2.sqlite file."
    ))
}

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

pub(super) fn codex_id(session: &str) -> Option<&str> {
    let name = session.rsplit('/').next()?;
    if uuid(name) {
        return Some(name);
    }
    let value = name.strip_prefix("rollout-")?;
    let (stamp, id) = value.split_at_checked(20)?;
    // rollout-YYYY-MM-DDTHH-MM-SS-<uuid>.jsonl
    if !stamp.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 | 13 | 16 | 19 => b == b'-',
        10 => b == b'T',
        _ => b.is_ascii_digit(),
    }) {
        return None;
    }
    if stamp.as_bytes()[17] > b'5' {
        return None;
    }
    jiff::civil::DateTime::strptime("%Y-%m-%dT%H-%M-%S", &stamp[..19]).ok()?;
    uuid(id).then_some(id)
}

// The workspace bundles SQLite without JSON1. Deserialize just the
// reference fields. Unknown projection fields are skipped, never retained.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Projection<'a> {
    driver: Option<&'a str>,
    #[serde(borrow)]
    native_thread_ref: Native<'a>,
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Native<'a> {
    driver: &'a str,
    strength: &'a str,
    native_id: &'a str,
}

impl Links {
    pub fn read(path: &Path) -> Result<Self> {
        Self::query(path).map_err(|_| {
            cli_error(
                "Could not read T3 Code provider links. Expected a readable T3 Code v2 database.",
            )
        })
    }

    fn query(path: &Path) -> sqlite::Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::new().with_read_only())?;
        let columns =
            db.prepare("SELECT * FROM orchestration_v2_projection_provider_threads LIMIT 0")?;
        let has_driver = columns.column_names().iter().any(|n| n == "driver");
        let mut query = db.prepare(if has_driver {
            "SELECT payload_json,driver FROM orchestration_v2_projection_provider_threads
             WHERE driver IN ('claudeAgent','codex')"
        } else {
            "SELECT payload_json,NULL FROM orchestration_v2_projection_provider_threads"
        })?;
        let mut links = Self::default();
        while query.next()? == State::Row {
            let Ok(text) = query.read::<String, _>(0) else {
                continue;
            };
            let Ok(payload) = serde_json::from_str::<Projection<'_>>(&text) else {
                continue;
            };
            let native = payload.native_thread_ref;
            if native.strength != "strong"
                || !uuid(native.native_id)
                || payload.driver.is_some_and(|driver| driver != native.driver)
                || (has_driver && query.read::<String, _>(1)? != native.driver)
                || (!has_driver && payload.driver.is_none())
            {
                continue;
            }
            let set = match native.driver {
                "claudeAgent" => &mut links.claude,
                "codex" => &mut links.codex,
                _ => continue,
            };
            set.insert(native.native_id.to_ascii_lowercase());
        }
        Ok(links)
    }
    pub fn matches_claude(&self, id: &str) -> bool {
        uuid(id) && self.claude.contains(&id.to_ascii_lowercase())
    }
    pub fn includes_claude_file(&self, path: &Path) -> bool {
        turbotokens_adapter_claude::native_session_id(path)
            .is_some_and(|id| self.matches_claude(id))
    }

    #[cfg(test)]
    fn matches_codex(&self, session: &str) -> bool {
        codex_id(session).is_some_and(|v| self.codex.contains(&v.to_ascii_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::{EnvVarsGuard, Fixture};
    const ID: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn selects_only_strong_driver_matched_refs_and_exact_rollouts() {
        let f = Fixture::new();
        let p = f.path("statev2.sqlite");
        let db = sqlite::open(&p).unwrap();
        db.execute("CREATE TABLE orchestration_v2_projection_provider_threads(driver TEXT,payload_json TEXT);
           INSERT INTO orchestration_v2_projection_provider_threads VALUES('codex','malformed');").unwrap();
        for (driver, inner, strength, id) in [
            ("codex", "codex", "strong", ID),
            ("codex", "codex", "strong", ID),
            ("claudeAgent", "claudeAgent", "weak", ID),
            (
                "claudeAgent",
                "codex",
                "strong",
                "aaaaaaaa-1111-2222-3333-444444444444",
            ),
            ("claudeAgent", "claudeAgent", "strong", "/private/path"),
        ] {
            let payload = serde_json::json!({"driver":driver,"nativeThreadRef":{"driver":inner,"nativeId":id,"strength":strength}});
            db.execute(format!("INSERT INTO orchestration_v2_projection_provider_threads VALUES('{driver}','{payload}')")).unwrap();
        }
        let links = Links::query(&p).unwrap();
        assert_eq!(links.codex.len(), 1);
        assert!(links.claude.is_empty());
        assert!(links.matches_codex(ID));
        assert!(links.matches_codex(&format!("2026/12/03/rollout-2026-12-03T10-30-35-{ID}")));
        assert!(!links.matches_codex(&format!("copy-{ID}")));
        assert!(!links.matches_codex(&format!("rollout-2024-02-29T00-00-60-{ID}")));
        assert!(!links.matches_codex(&format!("rollout-9999-99-99T64-88-91-{ID}")));
        assert!(!links.matches_codex(&format!("rollout-prefix-{ID}")));
        assert!(!links.matches_codex(&format!("{ID}-copy")));
        assert!(!links.matches_claude(ID));
    }

    #[test]
    fn claude_selects_only_direct_session_files_and_named_subagents() {
        let mut links = Links::default();
        links.claude.insert(ID.into());
        let matches =
            |tail: &str| links.includes_claude_file(&Path::new("projects").join("demo").join(tail));
        assert!(matches(&format!("{ID}.jsonl")));
        let nested = Path::new("projects/my-account/.claude/projects");
        assert!(links.includes_claude_file(&nested.join("demo").join(format!("{ID}.jsonl"))));
        assert!(!links.includes_claude_file(&nested.join(ID).join("unrelated.jsonl")));
        assert!(matches(&format!("{ID}/subagents/agent-worker.jsonl")));
        assert!(!matches(&format!("{ID}/unrelated.jsonl")));
        assert!(!matches(&format!("{ID}/subagents/unrelated.jsonl")));
        assert!(!matches(&format!("copy-{ID}.jsonl")));
        assert_eq!(
            codex_id(&format!("2026/01/01/rollout-2026-01-01T12-34-56-{ID}")),
            codex_id(ID)
        );
    }

    #[test]
    fn explicit_database_has_precedence_and_is_never_created() {
        let f = Fixture::new();
        let path = f.path("statev2.sqlite");
        let _guard =
            EnvVarsGuard::set_many([("T3CODE_STATE_DB", Some(path.clone().into_os_string()))]);
        assert!(state_file().is_err());
        assert!(!path.exists());
        sqlite::open(&path).unwrap();
        assert_eq!(state_file().unwrap(), path);
        assert!(Links::read(&path).is_err());
    }
}
