//! Opt-in, read-only provider scans. Only fully read sessions are committed.
mod claude;
mod state;
#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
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

#[derive(Deserialize)]
struct ChatList<'a> {
    #[serde(borrow)]
    items: Vec<&'a RawValue>,
    has_more: Option<bool>,
    total: Option<u64>,
}

#[derive(Deserialize)]
struct ChatItem<'a> {
    id: String,
    #[serde(borrow)]
    update_time: Option<&'a RawValue>,
}

// Deriving Deserialize for a struct also accepts positional arrays.
// A conversation list and its metadata must both be JSON objects.
fn chat_object<'a, T: Deserialize<'a>>(data: &'a [u8]) -> Option<T> {
    if !data.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    serde_json::from_slice(data).ok()
}

fn chat_revision(raw: &RawValue) -> Option<Cow<'_, str>> {
    // Validate the date, but hash its original JSON. Distinct decimal
    // timestamps can round to the same floating-point number.
    let value: Value = serde_json::from_str(raw.get()).ok()?;
    let time = timestamp(&value)?;
    if !(1..253402300800000).contains(&time.as_millis()) {
        return None;
    }
    // An older snapshot may have rounded a decimal to the exact spelling
    // of a later edit. Recheck it once, keeping integer and string cache hits.
    Some(if value.is_f64() {
        Cow::Owned(format!("decimal:{}", raw.get()))
    } else {
        Cow::Borrowed(raw.get())
    })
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
    item["id"].as_str().filter(|id| valid_identifier(id))
}

fn valid_identifier(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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
        // A later page can supersede a cache hit or an apparently complete
        // history. Resolve duplicates before starting any event downloads.
        let mut order = Vec::new();
        let mut listings: HashMap<String, claude::Listing> = HashMap::new();
        let mut bridges = HashSet::new();
        let finished = self.pages("/v1/code/sessions?limit=100", |items: Vec<Value>| {
            let before = listings.len() + bridges.len();
            let mut malformed = false;
            for item in items {
                if item["environment_kind"] == "bridge" {
                    if let Some(id) = identifier(&item) {
                        bridges.insert(id.to_owned());
                    }
                    continue;
                }
                let Some(id) = identifier(&item) else {
                    // Check the rest of this page for valid advances even
                    // though the incomplete list cannot authorize downloads.
                    malformed = true;
                    continue;
                };
                listings
                    .entry(id.to_owned())
                    .or_insert_with(|| {
                        order.push(id.to_owned());
                        claude::Listing::default()
                    })
                    .record(&item);
            }
            if malformed {
                return Err(self.invalid("session metadata"));
            }
            Ok(listings.len() + bridges.len() > before)
        });
        let mut downloads = Vec::new();
        for id in order {
            let listing = &listings[&id];
            let Some((key, revision)) =
                state.pending(self.source, &self.account, &id, listing.stamp().as_deref())
            else {
                continue;
            };
            let previous = state
                .ledger
                .sessions
                .get(&key)
                .and_then(|s| s.listed_sequence);
            let unread = state.unread_sequence(&key);
            if let Some(current) = listing.expected()
                && Some(current) < unread.max(previous)
            {
                incomplete.get_or_insert_with(|| self.invalid("session listing"));
                continue;
            }
            downloads.push((id, key, revision, listing.expected(), unread));
        }
        // Save all observed advances before the first fetch. A failed session
        // or interrupted process must not reopen older edits on a later run.
        state.remember_listings(
            downloads
                .iter()
                .filter_map(|(_, key, _, n, _)| Some((key.as_str(), (*n)?))),
        )?;
        // Propagate list errors only after saving the advances. A bad row
        // or a transport failure on a later page must not reopen older edits.
        let finished = finished?;
        for (id, key, revision, listed, unread) in downloads {
            let prior = state.ledger.sessions.get(&key);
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
            // Normalize before deciding how to order tied results, even
            // when this read did not follow an interruption.
            history.remove_unnumbered_copies();
            // The final system event alone cannot prove that the preceding
            // message or result survived a partial history response.
            // A listing repeated after an interrupted scan still describes
            // the target, not the events actually returned. An older stream
            // with no event numbers cannot clear that pending target. A
            // system event alone cannot date an unnumbered counter either.
            let unnumbered_retry = unread.is_some() && history.has_unnumbered_tokens();
            if history.behind(listed)
                || history.latest < unread
                || (unnumbered_retry && history.latest_usage.is_none())
                || history.latest < prior.and_then(|s| s.event_sequence)
                || history.latest_usage < prior.and_then(|s| s.usage_sequence)
            {
                incomplete.get_or_insert_with(|| self.invalid("session history"));
                continue;
            }
            let Some(replay) =
                claude::checked_replay(history.events, prior, |id| state.message_key(&key, id))
            else {
                incomplete.get_or_insert_with(|| self.invalid("session history"));
                continue;
            };
            // A repeated usage position cannot confirm a larger unnumbered
            // tail. Leave the saved session intact for the next normal scan.
            let repeated = unnumbered_retry
                && prior.is_some_and(|saved| {
                    history.latest_usage == saved.usage_sequence
                        && claude::usage_increased(saved, &replay.rows)
                });
            if repeated || (replay.rows.is_empty() && state.has_counts(&key)) {
                incomplete.get_or_insert_with(|| self.invalid("session history"));
                continue;
            }
            state.commit(
                self.source,
                key,
                revision,
                state::Progress {
                    event_sequence: history.latest,
                    usage_sequence: history.latest_usage,
                    message_keys: replay.message_keys,
                    message_counts: replay.message_counts,
                    message_positions: replay.message_positions,
                    fragment_positions: replay.fragment_positions,
                    mixed_positions: replay.mixed_positions,
                    result_sequences: replay.result_sequences,
                    // A timestamp-only page does not revoke a numbered marker.
                    listed_sequence: listed
                        .or(unread)
                        .or_else(|| prior.and_then(|s| s.listed_sequence)),
                },
                replay.rows,
            )?;
        }
        state.clear_completed_listings()?;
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
        let mut fetched = HashSet::new();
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
                let ChatList {
                    items,
                    total,
                    has_more,
                } = chat_object(&data).ok_or_else(|| self.invalid("conversation metadata"))?;
                let before = listed.len();
                let mut chats = Vec::with_capacity(items.len());
                for raw in &items {
                    let item: ChatItem = chat_object(raw.get().as_bytes())
                        .ok_or_else(|| self.invalid("conversation metadata"))?;
                    if !valid_identifier(&item.id) {
                        return Err(self.invalid("conversation identifier"));
                    }
                    listed.insert(item.id.clone());
                    chats.push(item);
                }
                // Discard a replayed page before using its metadata.
                if !items.is_empty() && listed.len() == before {
                    incomplete = true;
                    break;
                }
                for item in chats {
                    let id = item.id.as_str();
                    // A cache hit can be superseded on a later page or in
                    // the archive. Only a detail request settles the scan.
                    if fetched.contains(id) {
                        continue;
                    }
                    let stamp = item.update_time.and_then(chat_revision);
                    let Some((key, revision)) =
                        state.pending(self.source, &self.account, id, stamp.as_deref())
                    else {
                        continue;
                    };
                    fetched.insert(id.to_owned());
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
                    state.commit(self.source, key, revision, state::Progress::default(), rows)?;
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
                if items.is_empty() && (promised || more) {
                    incomplete = true;
                    break;
                }
                if !more && !probe {
                    incomplete |= (listed.len() as u64) < largest_total;
                    break;
                }
                promised = more;
            }
        }
        if incomplete {
            return Err(self.invalid("conversation data"));
        }
        Ok(())
    }
}
