//! Opt-in, read-only provider scans. Only fully read sessions are committed.
mod claude;
mod state;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use turbotokens_adapter_all::cloud::{Counts, Ledger, RequestTotals, Source, state_path};

use super::{chat_import::estimator, limits};
use crate::{
    Align, Result, SimpleTable, TimestampMs, cli::SharedArgs, cli_error, format_number, http,
    parse_ts_timestamp, print_json_or_jq, terminal_style,
};
use state::State;

type Rows = BTreeMap<(String, String), RequestTotals>;

pub(crate) fn run(daily: bool, json: bool, forget: bool) -> Result<()> {
    let path = state_path()
        .ok_or_else(|| cli_error("Set HOME or XDG_STATE_HOME to locate cloud usage."))?;
    if forget {
        state::forget(&path)?;
        if json {
            println!("[]");
        } else {
            println!("Saved cloud usage removed.");
        }
        return Ok(());
    }
    let claude = limits::claude_access_token();
    let codex = limits::codex_auth();
    if claude.is_none() && codex.is_none() {
        return Err(cli_error(
            "Sign in with Claude Code or Codex, then run turbotokens cloud again.",
        ));
    }
    let mut state = State::open(path)?;
    let mut errors = Vec::new();
    if let Some(token) = claude {
        let mut client = Client::new(Source::Claude, "https://api.anthropic.com", token);
        if let Err(e) = client.sessions(&mut state) {
            errors.push(e.to_string());
        }
    }
    if let Some(auth) = codex {
        let mut client = Client::new(
            Source::ChatGPT,
            "https://chatgpt.com/backend-api",
            auth.access_token,
        );
        client.account = auth.account_id.unwrap_or_default();
        if let Err(e) = client.chats(&mut state) {
            errors.push(e.to_string());
        }
    }
    if !errors.is_empty() {
        return Err(cli_error(errors.join("\n")));
    }
    report(&state.ledger, daily, json)
}

type Report<'a> = BTreeMap<(&'a str, Source, &'a str, u8), Counts>;

fn group(ledger: &Ledger, daily: bool) -> Report<'_> {
    let mut rows = BTreeMap::<_, Counts>::new();
    for session in ledger.sessions.values() {
        for row in &session.rows {
            let period = if daily {
                &row.day
            } else {
                row.day.get(..7).unwrap_or(&row.day)
            };
            *rows
                .entry((period, session.source, row.model.as_str(), session.rule))
                .or_default() += row.usage.counts;
        }
    }
    rows
}

fn report_json(rows: Report<'_>, daily: bool) -> Value {
    let column = if daily { "day" } else { "month" };
    Value::Array(
        rows.into_iter()
            .map(|((period, source, model, rule), counts)| {
                json!({
                    (column): period,
                    "source": source.label(),
                    "rule": rule,
                    "estimated": source == Source::ChatGPT,
                    "model": model,
                    "inputTokens": counts.input,
                    "outputTokens": counts.output,
                    "cacheCreationTokens": counts.cache_write,
                    "cacheReadTokens": counts.cache_read,
                    "totalTokens": counts.total(),
                })
            })
            .collect(),
    )
}

fn report(ledger: &Ledger, daily: bool, json: bool) -> Result<()> {
    let rows = group(ledger, daily);
    if json {
        return print_json_or_jq(report_json(rows, daily), None, false);
    }
    if rows.is_empty() {
        println!("No cloud usage found.");
        return Ok(());
    }
    let mut table = SimpleTable::new(
        vec![
            if daily { "Day (UTC)" } else { "Month" },
            "Source",
            "Model",
            "Tokens",
        ],
        vec![Align::Left, Align::Left, Align::Left, Align::Right],
        terminal_style(&SharedArgs::with_defaults()),
    );
    for ((period, source, model, _), counts) in rows {
        table.push(vec![
            period.into(),
            source.label().into(),
            crate::escape_terminal_text(model).into_owned(),
            format_number(counts.total()),
        ]);
    }
    table.print()?;
    Ok(())
}

struct Client<'a> {
    source: Source,
    origin: &'a str,
    auth: String,
    account: String,
    agent: ureq::Agent,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    next_cursor: Option<String>,
    has_more: Option<bool>,
}

// A missing or malformed page invalidates this history only. Propagate
// service, authentication and transport failures to stop the whole scan.
enum PageEnd {
    Complete,
    Incomplete(crate::CliError),
}

fn timestamp(value: &Value) -> Option<TimestampMs> {
    if let Some(n) = value.as_f64().or_else(|| value.as_str()?.parse().ok()) {
        let ms = if n < 1e11 { n * 1000.0 } else { n };
        if !(1.0..253402300800000.0).contains(&ms) {
            return None;
        }
        Some(TimestampMs::from_millis(ms as i64))
    } else {
        parse_ts_timestamp(value.as_str()?)
    }
}

fn identifier(item: &Value) -> Option<&str> {
    item["id"].as_str().filter(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl<'a> Client<'a> {
    fn new(source: Source, origin: &'a str, token: String) -> Self {
        Self {
            source,
            origin,
            auth: format!("Bearer {token}"),
            account: String::new(),
            agent: http::cloud_agent(),
        }
    }

    fn invalid(&self, section: &str) -> crate::CliError {
        cli_error(format!(
            "{} returned invalid {section}. Run turbotokens cloud again to resume.",
            self.source.label()
        ))
    }

    fn get(&self, path: &str) -> std::result::Result<Vec<u8>, u16> {
        let mut headers = vec![("Authorization", self.auth.as_str())];
        match self.source {
            Source::Claude => {
                headers.push(("anthropic-version", "2023-06-01"));
                if self.account.is_empty() {
                    headers.push(("anthropic-beta", "oauth-2025-04-20"));
                } else {
                    headers.push(("anthropic-beta", "ccr-byoc-2025-07-29"));
                    headers.push(("x-organization-uuid", self.account.as_str()));
                }
            }
            Source::ChatGPT if !self.account.is_empty() => {
                headers.push(("chatgpt-account-id", self.account.as_str()))
            }
            _ => {}
        }
        http::cloud_get(&self.agent, &format!("{}{path}", self.origin), &headers)
    }

    fn error(&self, status: u16) -> crate::CliError {
        let (name, login) = match self.source {
            Source::Claude => ("Claude Code", "Claude Code"),
            Source::ChatGPT => ("ChatGPT", "Codex"),
        };
        cli_error(match status {
            401 => format!(
                "Your {name} sign-in expired, so sign in again with {login} and rerun turbotokens cloud."
            ),
            403 => format!("{name} refused access to history with this {login} sign-in."),
            0 => format!("Could not read {name} history. Run turbotokens cloud again to resume."),
            _ => format!(
                "{name} returned HTTP {status}. Run turbotokens cloud again later to resume."
            ),
        })
    }

    fn decode<T: DeserializeOwned>(&self, path: &str, data: &[u8]) -> Result<T> {
        serde_json::from_slice(data).map_err(|e| {
            let kind = if path.contains("/events?") {
                "events"
            } else if path.starts_with("/v1/") {
                "session list"
            } else {
                "profile"
            };
            self.invalid(&format!(
                "{kind} JSON ({:?}, line {}, column {})",
                e.classify(),
                e.line(),
                e.column()
            ))
        })
    }

    // The visitor reports new records, including bridges and non-usage
    // events. Allow two overlapping pages before giving up on this read.
    fn pages<T: DeserializeOwned>(
        &self,
        path: &str,
        mut visit: impl FnMut(Vec<T>) -> Result<bool>,
    ) -> Result<PageEnd> {
        let mut url = path.to_owned();
        let mut seen = HashSet::new();
        let mut stalled = 0;
        loop {
            let data = match self.get(&url) {
                Ok(bytes) => bytes,
                Err(status @ (404 | 410)) => return Ok(PageEnd::Incomplete(self.error(status))),
                Err(status) => return Err(self.error(status)),
            };
            let page: Page<T> = match self.decode(path, &data) {
                Ok(page) => page,
                Err(error) => return Ok(PageEnd::Incomplete(error)),
            };
            drop(data);
            stalled = if visit(page.data)? { 0 } else { stalled + 1 };
            let Some(cursor) = page.next_cursor.filter(|s| !s.trim().is_empty()) else {
                if page.has_more == Some(true) {
                    return Ok(PageEnd::Incomplete(self.invalid("pagination data")));
                }
                return Ok(PageEnd::Complete);
            };
            url = format!("{path}&cursor={}", encode(&cursor));
            if stalled >= 3 || !seen.insert(cursor) {
                return Ok(PageEnd::Incomplete(self.invalid("pagination data")));
            }
        }
    }

    fn sessions(&mut self, state: &mut State) -> Result<()> {
        eprintln!("Checking Claude Code cloud sessions…");
        let path = "/api/oauth/profile";
        let profile: Value = self.decode(path, &self.get(path).map_err(|s| self.error(s))?)?;
        self.account = profile["organization"]["uuid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| self.invalid("profile data"))?
            .into();
        let mut changed = 0;
        let mut incomplete = None;
        let mut visited = HashSet::new();
        let mut bridges = HashSet::new();
        let finished = self.pages("/v1/code/sessions?limit=100", |items: Vec<Value>| {
            let before = visited.len() + bridges.len();
            for item in items {
                if item["environment_kind"] == "bridge" {
                    if let Some(id) = identifier(&item) {
                        bridges.insert(id.to_owned());
                    }
                    continue;
                }
                let id = identifier(&item).ok_or_else(|| self.invalid("session metadata"))?;
                if !visited.insert(id.to_owned()) {
                    continue;
                }
                let running = matches!(
                    item["session_status"].as_str(),
                    Some("running" | "active" | "starting" | "in_progress")
                );
                let expected = ["last_event_sequence_num", "last_event_sequence"]
                    .iter()
                    .filter_map(|k| claude::sequence(&item[k]))
                    .find(|&n| n > 0);
                let stamp = expected.map(|n| format!("{running}:{n}")).or_else(|| {
                    ["last_event_at", "updated_at"]
                        .iter()
                        .map(|k| &item[k])
                        .find(|v| !v.is_null() && **v != 0 && **v != "")
                        .map(|v| format!("{running}:{v}"))
                });
                let Some((key, revision)) =
                    state.pending(self.source, &self.account, id, stamp.as_deref())
                else {
                    continue;
                };
                changed += 1;
                eprintln!("Reading Claude Code cloud session {changed}…");
                let mut history = claude::History::default();
                let end = self.pages(
                    &format!("/v1/code/sessions/{id}/events?limit=500"),
                    |page| Ok(history.append_page(page)),
                )?;
                if let PageEnd::Incomplete(error) = end {
                    incomplete.get_or_insert(error);
                    continue;
                }
                if history.behind(expected) {
                    incomplete.get_or_insert_with(|| self.invalid("session history"));
                    continue;
                }
                let rows = claude::replay(history.events);
                if rows.is_empty() && state.has_counts(&key) {
                    incomplete.get_or_insert_with(|| self.invalid("session history"));
                    continue;
                }
                state.commit(self.source, key, revision, rows)?;
            }
            Ok(visited.len() + bridges.len() > before)
        })?;
        if let PageEnd::Incomplete(error) = finished {
            return Err(error);
        }
        if let Some(error) = incomplete {
            return Err(error);
        }
        Ok(())
    }

    fn chats(&self, state: &mut State) -> Result<()> {
        const LIMIT: usize = 28;
        let mut incomplete = false;
        eprintln!("Checking ChatGPT conversations…");
        let mut active = HashSet::new();
        let mut changed = 0;
        for archived in [false, true] {
            let suffix = if archived { "&is_archived=true" } else { "" };
            let mut offset = 0;
            let mut expected = None;
            let mut largest_total = 0;
            let mut promised = false;
            let mut listed = HashSet::new();
            loop {
                let path =
                    format!("/conversations?offset={offset}&limit={LIMIT}&order=updated{suffix}");
                let data = match self.get(&path) {
                    Ok(data) => data,
                    Err(400 | 404 | 422) if archived && offset == 0 => break,
                    Err(status) => return Err(self.error(status)),
                };
                let page: Value =
                    serde_json::from_slice(&data).map_err(|_| self.invalid("JSON"))?;
                let items = page["items"]
                    .as_array()
                    .ok_or_else(|| self.invalid("conversation metadata"))?;
                let has_more = page["has_more"].as_bool();
                let total = page["total"].as_u64();
                if (has_more.is_none() && !page["has_more"].is_null())
                    || (total.is_none() && !page["total"].is_null())
                {
                    return Err(self.invalid("pagination data"));
                }
                let before = listed.len();
                for item in items {
                    let id =
                        identifier(item).ok_or_else(|| self.invalid("conversation identifier"))?;
                    // Moving a chat to the archive advances that list, but
                    // its detail only needs to be fetched once per scan.
                    if !listed.insert(id.to_owned()) || active.contains(id) {
                        continue;
                    }
                    // A placeholder must not freeze an answer in the cache.
                    // Keep the original precision for valid revisions.
                    let stamp = item
                        .get("update_time")
                        .filter(|v| {
                            timestamp(v).is_some_and(|time| {
                                (1..253402300800000).contains(&time.as_millis())
                            })
                        })
                        .map(Value::to_string);
                    let Some((key, revision)) =
                        state.pending(self.source, &self.account, id, stamp.as_deref())
                    else {
                        continue;
                    };
                    changed += 1;
                    eprintln!("Reading ChatGPT conversation {changed}…");
                    let bytes = match self.get(&format!("/conversation/{id}")) {
                        Ok(data) => data,
                        Err(404) => continue,
                        Err(s) => return Err(self.error(s)),
                    };
                    let Some(rows) = estimator::chatgpt(&bytes) else {
                        incomplete = true;
                        continue;
                    };
                    // A draft can legitimately be empty, but an empty tree
                    // is never proof that an earlier reply disappeared.
                    // Leave the revision open for a later, complete read.
                    if rows.is_empty() {
                        incomplete |= state.has_counts(&key);
                        continue;
                    }
                    state.commit(self.source, key, revision, rows)?;
                }
                offset += items.len() as u64;
                // Follow the latest count for pagination. A smaller count
                // cannot prove that a missing chat was deleted mid-scan.
                expected = total.or(expected);
                largest_total = largest_total.max(total.unwrap_or(0));
                let more = has_more == Some(true) || expected.is_some_and(|n| offset < n);
                // Without either marker a full page warrants a probe. Only
                // that probe can legitimately return an empty next page.
                let probe = has_more.is_none() && expected.is_none() && items.len() >= LIMIT;
                if before == listed.len() && (promised || more || !items.is_empty()) {
                    incomplete = true;
                    break;
                }
                if !more && !probe {
                    incomplete |= (listed.len() as u64) < largest_total;
                    break;
                }
                promised = more;
            }
            if !archived {
                active = listed;
            }
        }
        if incomplete {
            return Err(self.invalid("conversation data"));
        }
        Ok(())
    }
}
