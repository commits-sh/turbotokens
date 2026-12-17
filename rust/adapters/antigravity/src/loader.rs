use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{LoadedEntry, PricingMap, Result, cli::SharedArgs, parse_tz};

use super::{
    parser::{
        AntigravityUsageEvent, TranscriptKeys, event_to_loaded, merge_usage_event,
        parse_sqlite_file, parse_sqlite_report, parse_transcript_file,
    },
    paths::{conversation_db_paths, transcript_paths, transcript_session_id},
};

/// Copies of one database may appear under multiple roots or come back after
/// a restart of the writer. Keep the highest multiplicity per session, not
/// per path. Two indistinguishable rows inside one file are still two turns.
type AnonymousRows = HashMap<(i64, [u64; 4]), usize>;

#[derive(Default)]
pub(super) struct AnonymousHistory(HashMap<String, AnonymousRows>);

impl AnonymousHistory {
    pub(super) fn filter_file(&mut self, events: &mut Vec<AntigravityUsageEvent>) {
        let mut occurrences = AnonymousRows::new();
        events.retain(|event| {
            if !event.identities.is_empty() {
                return true;
            }
            let key = (
                if event.timestamp_rank > 0 {
                    event.timestamp.as_millis()
                } else {
                    0
                },
                [
                    event.input_tokens,
                    event.cache_creation_tokens,
                    event.cache_read_tokens,
                    event.total_output_tokens,
                ],
            );
            let count = occurrences.entry(key).or_default();
            *count += 1;
            let high = self
                .0
                .entry(event.session_id.clone())
                .or_default()
                .entry(key)
                .or_default();
            if *count <= *high {
                return false;
            }
            *high = *count;
            true
        });
    }
}

/// Prefer the conversation database for each session. The CLI can write a
/// transcript before it creates a database or records any usage there.
pub fn load_entries(shared: &SharedArgs, pricing: &PricingMap) -> Result<Vec<LoadedEntry>> {
    crate::progress::track_usage_load(
        crate::progress::UsageLoadAgent("Antigravity"),
        shared.json,
        || load_entries_inner(shared, pricing),
    )
}

fn load_entries_inner(shared: &SharedArgs, pricing: &PricingMap) -> Result<Vec<LoadedEntry>> {
    let timezone = parse_tz(shared.timezone.as_deref());
    let database_paths = conversation_db_paths()?;
    let mut parsed_events = Vec::new();
    let mut history = AnonymousHistory::default();
    let mut keys = TranscriptKeys::default();
    let mut db_sessions = HashSet::new();
    for database_path in database_paths {
        // A newly created file may not have a SQLite header yet. Keep
        // reporting errors for non-empty malformed databases.
        if fs::metadata(&database_path)?.len() == 0 {
            continue;
        }
        let mut rows = parse_sqlite_report(&database_path)?;
        if let Some(first) = rows.first() {
            db_sessions.insert(first.session_id.clone());
        }
        history.filter_file(&mut rows);
        parsed_events.extend(rows);
    }
    for path in transcript_paths()? {
        if !db_sessions.contains(&transcript_session_id(&path)) {
            parsed_events.extend(parse_transcript_file(&path, &mut keys)?);
        }
    }
    let mut events = deduplicate_events(parsed_events);
    events.sort_by_key(|event| event.timestamp);
    Ok(events
        .into_iter()
        .map(|event| event_to_loaded(event, timezone.as_ref(), shared.mode, pricing))
        .collect())
}

/// Loads recent Antigravity entries (modified within the last 48 hours) for
/// `turbotokens statusline` today-cost and active-block calculations.
///
/// Unlike [`load_entries`], this skips old historical `.db` files by mtime
/// (including SQLite WAL sidecars), ignores locked/corrupt `.db` files
/// gracefully, and includes transcript-only sessions whose conversations do not
/// yet have a readable `.db` file so statusline `today_cost` never contradicts
/// `session_cost`.
pub fn load_statusline_entries(
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<LoadedEntry>> {
    const STATUSLINE_LOOKBACK: Duration = Duration::from_secs(48 * 60 * 60);
    let cutoff = SystemTime::now().checked_sub(STATUSLINE_LOOKBACK);
    let timezone = parse_tz(shared.timezone.as_deref());
    let mut parsed_events = Vec::new();
    let mut db_sessions = HashSet::new();

    let mut history = AnonymousHistory::default();
    let mut keys = TranscriptKeys::default();
    for database_path in conversation_db_paths()? {
        if !db_recently_modified(&database_path, cutoff) {
            continue;
        }
        if let Ok(mut db_events) = parse_sqlite_file(&database_path)
            && !db_events.is_empty()
        {
            if let Some(stem) = database_path.file_stem().and_then(|stem| stem.to_str()) {
                db_sessions.insert(stem.to_string());
            }
            history.filter_file(&mut db_events);
            parsed_events.extend(db_events);
        }
    }

    for transcript_path in transcript_paths()? {
        let session_id = transcript_session_id(&transcript_path);
        if db_sessions.contains(&session_id) || !path_recently_modified(&transcript_path, cutoff) {
            continue;
        }
        if let Ok(transcript_events) = parse_transcript_file(&transcript_path, &mut keys) {
            parsed_events.extend(transcript_events);
        }
    }

    let mut events = deduplicate_events(parsed_events);
    events.sort_by_key(|event| event.timestamp);
    Ok(events
        .into_iter()
        .map(|event| event_to_loaded(event, timezone.as_ref(), shared.mode, pricing))
        .collect())
}

fn path_recently_modified(path: &Path, cutoff: Option<SystemTime>) -> bool {
    let Some(cutoff) = cutoff else {
        return true;
    };
    let Ok(modified) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    modified >= cutoff
}

fn db_recently_modified(path: &Path, cutoff: Option<SystemTime>) -> bool {
    if path_recently_modified(path, cutoff) {
        return true;
    }
    let mut raw = OsString::from(path.as_os_str());
    raw.push("-wal");
    let wal_path = PathBuf::from(raw);
    wal_path.exists() && path_recently_modified(&wal_path, cutoff)
}

fn is_valid_session_id(session_id: &str) -> bool {
    if session_id.is_empty() || session_id.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(session_id).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

/// Loads Antigravity entries for a single `session_id` without scanning every
/// conversation database on disk. Checks matching `<session_id>.db` files first
/// and falls back to matching `brain/<session_id>/.system_generated/logs/transcript.jsonl`
/// files when no readable SQLite database exists for that session.
pub fn load_session_entries(
    session_id: &str,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<LoadedEntry>> {
    let trimmed = session_id.trim();
    if !is_valid_session_id(trimmed) {
        return Ok(Vec::new());
    }
    let timezone = parse_tz(shared.timezone.as_deref());
    let mut parsed_events = Vec::new();
    let mut history = AnonymousHistory::default();
    let mut keys = TranscriptKeys::default();
    for database_path in conversation_db_paths()? {
        if database_path.file_stem().and_then(|stem| stem.to_str()) == Some(trimmed)
            && let Ok(mut db_events) = parse_sqlite_file(&database_path)
        {
            history.filter_file(&mut db_events);
            parsed_events.extend(db_events);
        }
    }
    if parsed_events.is_empty() {
        for transcript_path in transcript_paths()? {
            if transcript_session_id(&transcript_path) == trimmed
                && let Ok(transcript_events) = parse_transcript_file(&transcript_path, &mut keys)
            {
                parsed_events.extend(transcript_events);
            }
        }
    }
    let mut events = deduplicate_events(parsed_events);
    events.sort_by_key(|event| event.timestamp);
    Ok(events
        .into_iter()
        .map(|event| event_to_loaded(event, timezone.as_ref(), shared.mode, pricing))
        .collect())
}

/// The report and the incremental stream must choose the same winners.
/// Index aliases as well as the first ID encountered, since a later copy
/// can be the link between two earlier records.
#[derive(Default)]
pub(super) struct EventIndex {
    slots: Vec<Option<AntigravityUsageEvent>>,
    indexes: HashMap<String, usize>,
}

impl EventIndex {
    pub(super) fn events(&self) -> impl Iterator<Item = &AntigravityUsageEvent> {
        self.slots.iter().flatten()
    }

    pub(super) fn by_key(&self, key: &str) -> Option<&AntigravityUsageEvent> {
        self.slots.get(*self.indexes.get(key)?)?.as_ref()
    }

    pub(super) fn contains(&self, event: &AntigravityUsageEvent) -> bool {
        event
            .identities
            .iter()
            .any(|id| self.indexes.contains_key(id))
    }

    pub(super) fn insert(
        &mut self,
        event: AntigravityUsageEvent,
        previous: &mut Vec<AntigravityUsageEvent>,
    ) -> Option<&AntigravityUsageEvent> {
        let mut matches: Vec<_> = event
            .identities
            .iter()
            .filter_map(|id| self.indexes.get(id).copied())
            .collect();
        matches.sort_unstable();
        matches.dedup();
        let index = if let Some(&first) = matches.first() {
            if matches.len() == 1 && self.slots[first].as_ref() == Some(&event) {
                return None;
            }
            let mut winner = self.slots[first].take().unwrap();
            previous.push(winner.clone());
            for &other in &matches[1..] {
                let duplicate = self.slots[other].take().unwrap();
                previous.push(duplicate.clone());
                merge_usage_event(&mut winner, duplicate);
            }
            merge_usage_event(&mut winner, event);
            let changed = previous.len() > 1 || winner != previous[0];
            self.slots[first] = Some(winner);
            if !changed {
                return None;
            }
            first
        } else {
            self.slots.push(Some(event));
            self.slots.len() - 1
        };
        let winner = self.slots[index].as_ref().unwrap();
        for id in &winner.identities {
            self.indexes.insert(id.clone(), index);
        }
        Some(winner)
    }
}

pub(super) fn deduplicate_events(
    events: impl IntoIterator<Item = AntigravityUsageEvent>,
) -> Vec<AntigravityUsageEvent> {
    let mut index = EventIndex::default();
    let mut previous = Vec::new();
    for event in events {
        previous.clear();
        index.insert(event, &mut previous);
    }
    index.slots.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use serde_json::json;
    use turbotokens_test_support::{EnvVarsGuard, Fixture};

    use super::*;
    use crate::parser::test_support::{
        UsageFixture, create_database, metadata_blob, step_metadata_blob, trajectory_metadata_blob,
    };

    fn shared(single_thread: bool) -> SharedArgs {
        SharedArgs {
            mode: crate::cli::CostMode::Calculate,
            single_thread,
            timezone: Some("UTC".to_string()),
            ..SharedArgs::default()
        }
    }

    fn load_from_fixture(fixture: &Fixture, single_thread: bool) -> Vec<LoadedEntry> {
        let pricing = PricingMap::load_embedded();
        load_from_fixture_with_pricing(fixture, single_thread, &pricing)
    }

    fn load_from_fixture_with_pricing(
        fixture: &Fixture,
        single_thread: bool,
        pricing: &PricingMap,
    ) -> Vec<LoadedEntry> {
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);
        load_entries(&shared(single_thread), pricing).unwrap()
    }

    fn snapshot_pricing() -> PricingMap {
        let mut pricing = PricingMap::default();
        assert_eq!(
            pricing.load_json(
                r#"{
                    "gemini-3-pro": {
                        "input_cost_per_token": 0.000001,
                        "output_cost_per_token": 0.000002,
                        "cache_creation_input_token_cost": 0.000001,
                        "cache_read_input_token_cost": 0.0000001
                    },
                    "gemini-3.6-flash": {
                        "input_cost_per_token": 0.000003,
                        "output_cost_per_token": 0.000004
                    }
                }"#
            ),
            2
        );
        pricing
    }

    #[test]
    fn report_waits_for_a_short_exclusive_save_and_counts_the_row_once() {
        let fixture = Fixture::new();
        let path = fixture.path("conversations/saving.db");
        let row = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                input_tokens: 100,
                ..Default::default()
            }),
            None,
            &[],
        );
        create_database(&path, &[], &[], &[]);
        // This row has no timestamp. It must inherit the saved file's time,
        // even when the reader starts before the writer commits.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_514_764_800))
            .unwrap();
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);
        let pricing = snapshot_pricing();
        let (locked, ready) = std::sync::mpsc::sync_channel(0);
        let writer_path = &path;
        let entries = std::thread::scope(|scope| {
            scope.spawn(move || {
                let writer = sqlite::open(writer_path).unwrap();
                writer.execute("BEGIN EXCLUSIVE").unwrap();
                {
                    let mut insert = writer
                        .prepare("INSERT INTO gen_metadata VALUES (1, ?1)")
                        .unwrap();
                    insert.bind((1, row.as_slice())).unwrap();
                    assert_eq!(insert.next().unwrap(), sqlite::State::Done);
                }
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(75));
                writer.execute("COMMIT").unwrap();
            });
            ready.recv().unwrap();
            load_entries(&shared(true), &pricing).unwrap()
        });
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].data.message.usage.input_tokens, 100);
        assert_eq!(
            entries[0].timestamp,
            crate::parser::file_modified_timestamp(&path)
        );
    }

    #[test]
    fn report_fails_on_a_persistent_lock_and_recovers_on_the_next_scan() {
        let fixture = Fixture::new();
        let path = fixture.path("conversations/busy.db");
        create_database(&path, &[], &[], &[]);
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);
        let writer = sqlite::open(&path).unwrap();
        writer.execute("BEGIN EXCLUSIVE").unwrap();
        let err = load_entries(&shared(true), &snapshot_pricing()).unwrap_err();
        assert!(err.to_string().contains("busy.db"), "{err}");
        writer.execute("ROLLBACK").unwrap();
        assert!(
            load_entries(&shared(true), &snapshot_pricing())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn loads_real_schema_rows_with_continuations_and_token_buckets() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/session.db");
        let first_usage = UsageFixture {
            input_tokens: 400,
            total_output_tokens: 200,
            cache_creation_tokens: 30,
            cache_read_tokens: 500,
            reasoning_tokens: 50,
            visible_output_tokens: 150,
            message_id: Some("message-1"),
            response_id: Some("response-1"),
            provider_assigned_message_id: Some("provider-1"),
            ..UsageFixture::default()
        };
        let continuation_usage = UsageFixture {
            input_tokens: 300,
            total_output_tokens: 100,
            reasoning_tokens: 25,
            visible_output_tokens: 75,
            message_id: Some("message-2"),
            response_id: Some("response-2"),
            ..UsageFixture::default()
        };
        create_database(
            &db_path,
            &[
                (
                    2,
                    metadata_blob(
                        None,
                        Some(continuation_usage),
                        Some((1_778_000_001, 0)),
                        &[],
                    ),
                ),
                (
                    1,
                    metadata_blob(
                        Some("Gemini 3 Pro"),
                        Some(first_usage),
                        Some((1_778_000_000, 123_000_000)),
                        &[],
                    ),
                ),
            ],
            &[],
            &[],
        );

        let entries = load_from_fixture_with_pricing(&fixture, true, &snapshot_pricing());

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(entries[1].model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(entries[0].data.message.id.as_deref(), Some("response-1"));
        assert_eq!(entries[0].data.message.usage.input_tokens, 400);
        assert_eq!(
            entries[0].data.message.usage.cache_creation_input_tokens,
            30
        );
        assert_eq!(entries[0].data.message.usage.cache_read_input_tokens, 500);
        assert_eq!(entries[0].data.message.usage.output_tokens, 150);
        assert_eq!(entries[0].extra_total_tokens, 50);
        assert_eq!(entries[1].data.message.usage.input_tokens, 300);
        assert_eq!(entries[1].data.message.usage.output_tokens, 75);
        assert_eq!(entries[1].extra_total_tokens, 25);
        assert!(entries[0].cost > 0.0);
    }

    #[test]
    fn decodes_model_id_without_counting_it_as_input_tokens() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("conversations/model-id.db"),
            &[(
                1,
                metadata_blob(
                    None,
                    Some(UsageFixture {
                        model_id: Some(246),
                        input_tokens: 4,
                        total_output_tokens: 6,
                        visible_output_tokens: 6,
                        response_id: Some("model-id-response"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_000, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );

        let entries = load_from_fixture(&fixture, true);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(entries[0].data.message.usage.input_tokens, 4);
    }

    #[test]
    fn falls_back_per_session_and_never_adds_a_transcript_to_its_database() {
        let fixture = Fixture::new();
        let row = r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:00Z","model":"gemini-4-neon","input_tokens":100,"cache_read_tokens":80,"output_tokens":17}"#;
        for session in ["early", "empty", "settled", "pending"] {
            let _ = fixture.write_file(
                format!("brain/{session}/.system_generated/logs/transcript.jsonl"),
                row,
            );
        }
        let _ = fixture.write_file("conversations/pending.db", "");
        let _ = fixture.write_file("brain/renamed/.system_generated/logs/transcript.jsonl",
            r#"{"response_id":"settled-message","type":"PLANNER_RESPONSE","input_tokens":200,"output_tokens":35}"#);
        create_database(&fixture.path("conversations/empty.db"), &[], &[], &[]);
        let blob = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                input_tokens: 200,
                total_output_tokens: 35,
                visible_output_tokens: 35,
                response_id: Some("settled-message"),
                ..UsageFixture::default()
            }),
            Some((1_796_698_800, 0)),
            &[],
        );
        create_database(
            &fixture.path("conversations/settled.db"),
            &[(1, blob)],
            &[],
            &[],
        );
        let entries = load_from_fixture(&fixture, true);
        assert_eq!(entries.len(), 4);
        for entry in entries {
            let u = entry.data.message.usage;
            let expected = if entry.session_id.as_ref() == "settled" {
                (200, 0, 35)
            } else {
                (100, 80, 17)
            };
            assert_eq!(
                (u.input_tokens, u.cache_read_input_tokens, u.output_tokens),
                expected
            );
        }
    }

    #[test]
    fn anonymous_turns_retain_multiplicity_across_mirrors() {
        let fixture = Fixture::new();
        let anon = r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:00Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":17}"#;
        let blob = metadata_blob(
            Some("gemini-4-neon"),
            Some(UsageFixture {
                input_tokens: 100,
                total_output_tokens: 17,
                visible_output_tokens: 17,
                ..UsageFixture::default()
            }),
            None,
            &[],
        );
        for name in ["one", "two"] {
            let _ = fixture.write_file(
                format!("{name}/brain/t/.system_generated/logs/transcript.jsonl"),
                format!("{anon}\n{anon}\n"),
            );
            create_database(
                &fixture.path(format!("{name}/conversations/d.db")),
                &[(1, blob.clone()), (2, blob.clone())],
                &[],
                &[],
            );
        }
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(format!(
                "{},{}",
                fixture.path("one").display(),
                fixture.path("two").display()
            ))),
        )]);
        let entries = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap();
        for session in ["t", "d"] {
            assert_eq!(
                entries
                    .iter()
                    .filter(|e| e.session_id.as_ref() == session)
                    .count(),
                2
            );
        }
    }

    #[test]
    fn loads_multiple_databases_consistently() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("one/conversations/one.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 20,
                        total_output_tokens: 45,
                        visible_output_tokens: 40,
                        reasoning_tokens: 5,
                        response_id: Some("one"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_000, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        create_database(
            &fixture.path("two/conversations/two.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 21,
                        total_output_tokens: 47,
                        visible_output_tokens: 41,
                        reasoning_tokens: 6,
                        response_id: Some("two"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_002, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let override_value = format!(
            "{},{}",
            fixture.path("one").display(),
            fixture.path("two").display()
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(override_value)),
        )]);

        let single_threaded = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap();
        let default_mode = load_entries(&shared(false), &PricingMap::load_embedded()).unwrap();

        assert_eq!(
            single_threaded
                .iter()
                .map(|entry| entry.data.message.id.clone())
                .collect::<Vec<_>>(),
            default_mode
                .iter()
                .map(|entry| entry.data.message.id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(single_threaded.len(), 2);
    }

    #[test]
    fn deduplicates_response_ids_across_databases() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("first/conversations/first.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 20,
                        total_output_tokens: 40,
                        visible_output_tokens: 35,
                        reasoning_tokens: 5,
                        message_id: Some("shared-message"),
                        response_id: Some("shared-response"),
                        provider_assigned_message_id: Some("shared-provider"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_000, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        create_database(
            &fixture.path("second/conversations/second.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 200,
                        total_output_tokens: 400,
                        visible_output_tokens: 350,
                        reasoning_tokens: 50,
                        message_id: Some("shared-message"),
                        response_id: Some("retry-response"),
                        provider_assigned_message_id: Some("shared-provider"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_001, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let override_value = format!(
            "{},{}",
            fixture.path("first").display(),
            fixture.path("second").display()
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(override_value)),
        )]);

        let entries = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].data.message.id.as_deref(),
            Some("shared-response")
        );
        assert_eq!(entries[0].data.message.usage.input_tokens, 200);
        assert_eq!(entries[0].data.message.usage.output_tokens, 350);
    }

    #[test]
    fn collects_steps_and_retries_and_deduplicates_source_copies() {
        let fixture = Fixture::new();
        let shared_usage = UsageFixture {
            input_tokens: 100,
            total_output_tokens: 50,
            cache_creation_tokens: 5,
            cache_read_tokens: 7,
            reasoning_tokens: 10,
            visible_output_tokens: 40,
            message_id: Some("message-1"),
            response_id: Some("response-1"),
            provider_assigned_message_id: Some("provider-1"),
            ..UsageFixture::default()
        };
        let retry_usage = UsageFixture {
            input_tokens: 80,
            total_output_tokens: 30,
            reasoning_tokens: 5,
            visible_output_tokens: 25,
            message_id: Some("message-1"),
            response_id: Some("retry-response"),
            provider_assigned_message_id: Some("provider-1"),
            ..UsageFixture::default()
        };
        let step_retry_usage = UsageFixture {
            input_tokens: 11,
            total_output_tokens: 22,
            reasoning_tokens: 2,
            visible_output_tokens: 20,
            message_id: Some("step-retry-message"),
            response_id: Some("step-retry-response"),
            provider_assigned_message_id: Some("step-retry-provider"),
            ..UsageFixture::default()
        };
        create_database(
            &fixture.path("conversations/session.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(shared_usage),
                    Some((1_778_100_001, 0)),
                    &[retry_usage],
                ),
            )],
            &[
                (
                    1,
                    step_metadata_blob(
                        None,
                        Some(shared_usage),
                        Some((1_778_100_000, 0)),
                        &[],
                        Some(7),
                    ),
                ),
                (
                    2,
                    step_metadata_blob(
                        Some("gemini-3-flash-agent"),
                        None,
                        Some((1_778_100_002, 0)),
                        &[step_retry_usage],
                        Some(7),
                    ),
                ),
            ],
            &[],
        );

        let entries = load_from_fixture(&fixture, true);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].data.message.usage.input_tokens, 100);
        assert_eq!(entries[0].data.message.usage.cache_creation_input_tokens, 5);
        assert_eq!(entries[0].data.message.usage.cache_read_input_tokens, 7);
        assert_eq!(entries[0].data.message.usage.output_tokens, 40);
        assert_eq!(entries[0].extra_total_tokens, 10);
        assert_eq!(entries[0].model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(entries[1].model.as_deref(), Some("gemini-3.5-flash-high"));
        assert_eq!(entries[1].data.message.usage.input_tokens, 11);
    }

    #[test]
    fn attributes_step_and_retry_usage_to_their_token_models() {
        let fixture = Fixture::new();
        let step_usage = UsageFixture {
            model_id: Some(246),
            input_tokens: 10,
            total_output_tokens: 5,
            visible_output_tokens: 5,
            response_id: Some("step-pro"),
            ..UsageFixture::default()
        };
        let retry_usage = UsageFixture {
            model_id: Some(290),
            input_tokens: 20,
            total_output_tokens: 4,
            visible_output_tokens: 4,
            response_id: Some("retry-opus"),
            ..UsageFixture::default()
        };
        create_database(
            &fixture.path("conversations/session.db"),
            &[(1, metadata_blob(Some("gemini-2.5-flash"), None, None, &[]))],
            &[(
                1,
                step_metadata_blob(
                    None,
                    Some(step_usage),
                    Some((1_778_400_000, 0)),
                    &[retry_usage],
                    None,
                ),
            )],
            &[],
        );

        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);
        // The embedded pricing snapshot omits Gemini models, so price the two
        // models explicitly to keep the attribution check self-contained.
        let mut pricing = PricingMap::default();
        assert_eq!(
            pricing.load_json(
                r#"{
                    "gemini-2.5-pro": {
                        "input_cost_per_token": 0.000001,
                        "output_cost_per_token": 0.000002
                    },
                    "claude-4-opus": {
                        "input_cost_per_token": 0.000003,
                        "output_cost_per_token": 0.000004
                    }
                }"#
            ),
            2
        );
        let entries = load_entries(&shared(true), &pricing).unwrap();

        assert_eq!(entries.len(), 2);
        let step = entries
            .iter()
            .find(|entry| entry.data.message.id.as_deref() == Some("step-pro"))
            .unwrap();
        let retry = entries
            .iter()
            .find(|entry| entry.data.message.id.as_deref() == Some("retry-opus"))
            .unwrap();
        assert_eq!(step.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(retry.model.as_deref(), Some("claude-4-opus"));
        let step_pricing = pricing.find("gemini-2.5-pro").unwrap();
        let retry_pricing = pricing.find("claude-4-opus").unwrap();
        let expected_step_cost = 10.0 * step_pricing.input + 5.0 * step_pricing.output;
        let expected_retry_cost = 20.0 * retry_pricing.input + 4.0 * retry_pricing.output;
        assert!((step.cost - expected_step_cost).abs() < 1e-15);
        assert!((retry.cost - expected_retry_cost).abs() < 1e-15);
        assert!(step.missing_pricing_model.is_none());
        assert!(retry.missing_pricing_model.is_none());
    }

    #[test]
    fn maps_required_aliases_and_keeps_unprovided_models_unprefixed() {
        let fixture = Fixture::new();
        let aliases = [
            "gemini-3-flash-agent",
            "gemini-3-flash-a",
            "gemini-3-flash-b",
            "gemini-3.6-flash",
            "gemini-unpriced-model",
        ];
        let rows = aliases
            .iter()
            .enumerate()
            .map(|(index, model)| {
                (
                    index as i64,
                    metadata_blob(
                        Some(model),
                        Some(UsageFixture {
                            input_tokens: 1,
                            total_output_tokens: 1,
                            visible_output_tokens: 1,
                            response_id: Some(match index {
                                0 => "alias-0",
                                1 => "alias-1",
                                2 => "alias-2",
                                3 => "alias-3",
                                _ => "alias-4",
                            }),
                            ..UsageFixture::default()
                        }),
                        Some((1_778_200_000 + index as u64, 0)),
                        &[],
                    ),
                )
            })
            .collect::<Vec<_>>();
        create_database(&fixture.path("conversations/session.db"), &rows, &[], &[]);

        let entries = load_from_fixture_with_pricing(&fixture, true, &snapshot_pricing());

        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.model.as_deref())
                .collect::<Vec<_>>(),
            vec![
                Some("gemini-3.5-flash-high"),
                Some("gemini-3.5-flash-high"),
                Some("gemini-3.5-flash-high"),
                Some("gemini-3.6-flash"),
                Some("gemini-unpriced-model"),
            ]
        );
        assert!(entries.iter().all(|entry| {
            !entry
                .missing_pricing_model
                .as_deref()
                .unwrap_or_default()
                .starts_with("google/")
        }));
        assert!(entries[3].missing_pricing_model.is_none());
        assert_eq!(
            entries[4].missing_pricing_model.as_deref(),
            Some("gemini-unpriced-model")
        );
    }

    #[test]
    fn uses_trajectory_timestamp_when_generation_timestamp_is_missing() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("conversations/session.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 2,
                        total_output_tokens: 3,
                        visible_output_tokens: 3,
                        ..UsageFixture::default()
                    }),
                    None,
                    &[],
                ),
            )],
            &[],
            &[trajectory_metadata_blob(1_778_300_000, 456_000_000)],
        );

        let entries = load_from_fixture(&fixture, true);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].date, "2026-05-09");
        assert_eq!(entries[0].data.timestamp, "2026-05-09T04:13:20.456Z");
    }

    #[test]
    fn snapshots_production_reports_for_focused_periods() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("first/conversations/first.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3-pro"),
                    Some(UsageFixture {
                        input_tokens: 100,
                        total_output_tokens: 40,
                        visible_output_tokens: 30,
                        reasoning_tokens: 10,
                        cache_creation_tokens: 5,
                        cache_read_tokens: 20,
                        response_id: Some("snapshot-first"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_000_000, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        create_database(
            &fixture.path("second/conversations/second.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-3.6-flash"),
                    Some(UsageFixture {
                        input_tokens: 200,
                        total_output_tokens: 50,
                        visible_output_tokens: 50,
                        response_id: Some("snapshot-second"),
                        ..UsageFixture::default()
                    }),
                    Some((1_780_876_800, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let pricing = snapshot_pricing();
        let entries = load_from_fixture_with_pricing(&fixture, true, &pricing);
        let periods = [
            crate::cli::AgentReportKind::Daily,
            crate::cli::AgentReportKind::Weekly,
            crate::cli::AgentReportKind::Monthly,
            crate::cli::AgentReportKind::Session,
        ];
        let reports = periods
            .into_iter()
            .map(|kind| {
                let rows = crate::report::summarize_entries(&entries, kind).unwrap();
                (
                    format!("{kind:?}").to_lowercase(),
                    json!({
                    "json": crate::report::report_from_rows(&rows, kind),
                    "table": rows.iter().map(|row| json!({
                        "firstColumn": turbotokens_core::first_column(kind),
                        "period": turbotokens_core::summary_period(row),
                            "models": row.models_used,
                            "input": row.input_tokens,
                            "output": row.output_tokens,
                            "cacheCreate": row.cache_creation_tokens,
                            "cacheRead": row.cache_read_tokens,
                            "total": row.total_tokens(),
                            "cost": row.total_cost,
                        })).collect::<Vec<_>>(),
                    }),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();

        insta::assert_json_snapshot!(reports);
    }

    #[test]
    fn propagates_database_open_and_query_errors() {
        let fixture = Fixture::new();
        let not_a_database = fixture.write_file("conversations/not-a-db.db", "not sqlite");
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);

        let error = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap_err();
        let message = error.to_string();

        assert!(message.contains(not_a_database.to_string_lossy().as_ref()));
        assert!(message.contains("open") || message.contains("database"));
    }

    #[test]
    fn propagates_missing_generation_table_errors() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/missing-table.db");
        let _ = fixture.create_dir_all("conversations");
        let connection = sqlite::open(&db_path).unwrap();
        connection
            .execute("CREATE TABLE other (id INTEGER)")
            .unwrap();
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);

        let error = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap_err();

        assert!(error.to_string().contains("gen_metadata"));
    }

    #[test]
    fn propagates_present_optional_table_schema_errors() {
        let fixture = Fixture::new();
        let db_path = fixture.path("conversations/bad-steps.db");
        let _ = fixture.create_dir_all("conversations");
        let connection = sqlite::open(&db_path).unwrap();
        connection
            .execute("CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB NOT NULL)")
            .unwrap();
        connection
            .execute("CREATE TABLE steps (idx INTEGER PRIMARY KEY, wrong BLOB)")
            .unwrap();
        connection
            .execute("CREATE TABLE trajectory_metadata_blob (data BLOB)")
            .unwrap();
        let data = metadata_blob(
            Some("gemini-3-pro"),
            Some(UsageFixture {
                input_tokens: 1,
                total_output_tokens: 1,
                visible_output_tokens: 1,
                ..UsageFixture::default()
            }),
            Some((1_778_000_000, 0)),
            &[],
        );
        let mut statement = connection
            .prepare("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)")
            .unwrap();
        statement.bind((1, 1_i64)).unwrap();
        statement.bind((2, data.as_slice())).unwrap();
        statement.next().unwrap();
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);

        let error = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap_err();

        assert!(error.to_string().contains("steps"));
    }

    #[test]
    fn propagates_malformed_metadata_errors() {
        let fixture = Fixture::new();
        create_database(
            &fixture.path("conversations/malformed.db"),
            &[(1, vec![0x0a, 0x01, 0x80])],
            &[],
            &[],
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);

        let error = load_entries(&shared(true), &PricingMap::load_embedded()).unwrap_err();

        assert!(error.to_string().contains("parse Antigravity metadata"));
    }

    #[test]
    fn database_and_transcript_labels_precede_the_numeric_model_fallback() {
        let fixture = Fixture::new();
        let path = fixture.path("conversations/s.db");
        let record = |id| UsageFixture {
            input_tokens: 1_000_000,
            response_id: Some(id),
            ..UsageFixture::default()
        };
        create_database(
            &path,
            &[
                (
                    1,
                    metadata_blob(Some("MODEL_PLACEHOLDER_M532"), Some(record("a")), None, &[]),
                ),
                (
                    2,
                    metadata_blob(
                        None,
                        Some(UsageFixture {
                            model_id: Some(1533),
                            ..record("b")
                        }),
                        None,
                        &[],
                    ),
                ),
                (
                    3,
                    metadata_blob(
                        None,
                        Some(UsageFixture {
                            model_id: Some(1534),
                            ..record("c")
                        }),
                        None,
                        &[],
                    ),
                ),
            ],
            &[(
                1,
                step_metadata_blob(
                    Some("Gemini 4 Carbon (High)"),
                    Some(UsageFixture {
                        model_id: Some(1532),
                        ..UsageFixture::default()
                    }),
                    None,
                    &[],
                    None,
                ),
            )],
            &[],
        );
        let _ = fixture.write_file("brain/s/.system_generated/logs/transcript.jsonl",
            r#"{"type":"PLANNER_RESPONSE","response_id":"b","model":"Gemini 4 Carbon","input_tokens":1000000}"#);
        let entries = load_from_fixture(&fixture, true);
        assert_eq!(entries.len(), 3);
        for (id, model, expected) in [
            ("a", "gemini-4-carbon", 4.0),
            ("b", "gemini-4-carbon", 4.0),
            ("c", "gemini-4-neon", 3.0),
        ] {
            let entry = entries
                .iter()
                .find(|e| e.data.message.id.as_deref() == Some(id))
                .unwrap();
            assert_eq!(entry.model.as_deref(), Some(model));
            assert!((entry.cost - expected).abs() < 1e-10);
        }
    }

    #[test]
    fn resolves_unknown_placeholder_ids_from_gen_metadata_and_prefers_concrete_context() {
        let fixture = Fixture::new();
        // Model ID 1999 is not in the static placeholder table, so steps referencing
        // 1999 must resolve via the per-DB gen_metadata map (gm.1.3 -> gm.1.19).
        // Model ID 1998 has no gen_metadata mapping, so a step with concrete context
        // still prefers context over unresolved model_placeholder_m998.
        let gm_usage = UsageFixture {
            model_id: Some(1999),
            input_tokens: 1_000,
            total_output_tokens: 200,
            visible_output_tokens: 200,
            response_id: Some("resp-1999"),
            ..UsageFixture::default()
        };
        let step_usage_mapped = UsageFixture {
            model_id: Some(1999),
            input_tokens: 1_000,
            total_output_tokens: 200,
            visible_output_tokens: 200,
            response_id: Some("resp-1999"),
            ..UsageFixture::default()
        };
        let step_usage_unmapped = UsageFixture {
            model_id: Some(1998),
            input_tokens: 500,
            total_output_tokens: 100,
            visible_output_tokens: 100,
            response_id: Some("resp-1998"),
            ..UsageFixture::default()
        };
        create_database(
            &fixture.path("conversations/dynamic-ids.db"),
            &[(
                1,
                metadata_blob(
                    Some("gemini-4-neon-xhigh"),
                    Some(gm_usage),
                    Some((1_778_500_000, 0)),
                    &[],
                ),
            )],
            &[
                (
                    1,
                    step_metadata_blob(
                        None,
                        Some(step_usage_mapped),
                        Some((1_778_500_000, 0)),
                        &[],
                        Some(24),
                    ),
                ),
                (
                    2,
                    step_metadata_blob(
                        Some("Gemini 4 Argon (High)"),
                        Some(step_usage_unmapped),
                        Some((1_778_500_005, 0)),
                        &[],
                        Some(24),
                    ),
                ),
            ],
            &[],
        );

        let entries = load_from_fixture(&fixture, true);

        assert_eq!(entries.len(), 2);
        let mapped = entries
            .iter()
            .find(|entry| entry.data.message.id.as_deref() == Some("resp-1999"))
            .unwrap();
        let unmapped = entries
            .iter()
            .find(|entry| entry.data.message.id.as_deref() == Some("resp-1998"))
            .unwrap();
        assert_eq!(mapped.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(unmapped.model.as_deref(), Some("gemini-4-argon"));
        assert!(mapped.cost > 0.0);
        assert!(unmapped.cost > 0.0);
        assert!(mapped.missing_pricing_model.is_none());
        assert!(unmapped.missing_pricing_model.is_none());
    }

    #[test]
    fn parent_transcript_label_cannot_price_an_unknown_retry() {
        let fixture = Fixture::new();
        let db = fixture.path("conversations/retry.db");
        let usage = |id, response| UsageFixture {
            input_tokens: 1_000_000,
            model_id: Some(id),
            response_id: Some(response),
            ..UsageFixture::default()
        };
        create_database(
            &db,
            &[
                (
                    1,
                    metadata_blob(
                        Some("Gemini 4 Carbon"),
                        Some(usage(1427, "parent")),
                        None,
                        &[usage(1536, "retry")],
                    ),
                ),
                (
                    2,
                    metadata_blob(None, Some(usage(342, "legacy")), None, &[]),
                ),
            ],
            &[],
            &[],
        );
        let _ = fixture.write_file("brain/retry/.system_generated/logs/transcript.jsonl",
            r#"{"type":"PLANNER_RESPONSE","response_id":"parent","model":"Gemini 4 Carbon","input_tokens":1000000}"#);
        let entries = load_from_fixture(&fixture, true);
        assert_eq!(entries.len(), 3);
        let find = |id| {
            entries
                .iter()
                .find(|e| e.data.message.id.as_deref() == Some(id))
                .unwrap()
        };
        assert_eq!(find("parent").model.as_deref(), Some("gemini-4-carbon"));
        assert_eq!(
            find("retry").model.as_deref(),
            Some("model_placeholder_m536")
        );
        assert!(find("retry").missing_pricing_model.is_some());
        assert_eq!(find("legacy").model.as_deref(), Some("gpt-oss-120b-medium"));
    }

    #[test]
    fn falls_back_to_sibling_transcript_when_db_only_has_unresolved_placeholder() {
        let fixture = Fixture::new();
        let session_id = "abc-transcript-fallback";
        create_database(
            &fixture.path(format!("conversations/{session_id}.db")),
            &[(
                1,
                metadata_blob(
                    None,
                    Some(UsageFixture {
                        model_id: Some(1997),
                        input_tokens: 2_000,
                        total_output_tokens: 500,
                        visible_output_tokens: 500,
                        response_id: Some("resp-transcript"),
                        ..UsageFixture::default()
                    }),
                    Some((1_778_600_000, 0)),
                    &[],
                ),
            )],
            &[],
            &[],
        );
        let _ = fixture.write_file(
            format!("brain/{session_id}/.system_generated/logs/transcript.jsonl"),
            [
                r#"{"step_index":0,"type":"USER_INPUT","content":"hello"}"#,
                r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-xhigh"}"#,
            ]
            .join("\n"),
        );

        let entries = load_from_fixture(&fixture, true);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model.as_deref(), Some("gemini-4-neon"));
        assert!(entries[0].cost > 0.0);
        assert!(entries[0].missing_pricing_model.is_none());
    }

    #[test]
    fn load_session_entries_rejects_invalid_and_traversal_session_ids() {
        let fixture = Fixture::new();
        let _ = fixture.write_file(
            "brain/valid-session/.system_generated/logs/transcript.jsonl",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:00Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":20}"#,
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);
        let pricing = PricingMap::load_embedded();
        let shared = shared(true);

        for invalid in [
            "",
            "   ",
            ".",
            "..",
            "../outside",
            "/tmp/target",
            "a/b",
            r"a\b",
            "bad\0id",
        ] {
            let entries = load_session_entries(invalid, &shared, &pricing).unwrap();
            assert!(
                entries.is_empty(),
                "expected invalid session_id {invalid:?} to return empty"
            );
        }

        let valid = load_session_entries("valid-session", &shared, &pricing).unwrap();
        assert_eq!(valid.len(), 1);
    }

    #[test]
    fn load_session_entries_falls_back_to_transcript_when_db_is_corrupt() {
        let fixture = Fixture::new();
        let session_id = "corrupt-db-session";
        let _ = fixture.write_file(
            format!("conversations/{session_id}.db"),
            "not a valid sqlite database",
        );
        let _ = fixture.write_file(
            format!("brain/{session_id}/.system_generated/logs/transcript.jsonl"),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:00Z","model":"gemini-4-neon","input_tokens":250,"output_tokens":50}"#,
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(fixture.root())),
        )]);

        let entries =
            load_session_entries(session_id, &shared(true), &PricingMap::load_embedded()).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(entries[0].data.message.usage.input_tokens, 250);
        assert_eq!(entries[0].data.message.usage.output_tokens, 50);
    }

    #[test]
    fn load_session_entries_deduplicates_transcripts_across_multiple_roots() {
        let fixture = Fixture::new();
        let session_id = "multi-root-session";
        let transcript = [
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:00Z","model":"gemini-4-neon","input_tokens":300,"output_tokens":75}"#,
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-08T02:00:05Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":25}"#,
        ]
        .join("\n");
        let _ = fixture.write_file(
            format!("active/brain/{session_id}/.system_generated/logs/transcript.jsonl"),
            &transcript,
        );
        let _ = fixture.write_file(
            format!("backup/brain/{session_id}/.system_generated/logs/transcript.jsonl"),
            &transcript,
        );
        let override_value = format!(
            "{},{}",
            fixture.path("active").display(),
            fixture.path("backup").display()
        );
        let _guard = EnvVarsGuard::set_many([(
            super::super::paths::ANTIGRAVITY_DATA_DIR_ENV,
            Some(OsString::from(override_value)),
        )]);

        let entries =
            load_session_entries(session_id, &shared(true), &PricingMap::load_embedded()).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].data.message.usage.input_tokens, 300);
        assert_eq!(entries[1].data.message.usage.input_tokens, 100);
    }
}
