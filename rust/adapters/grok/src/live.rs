use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
use turbotokens_adapter_common::live::{
    Burn, ByteCursor, Feed, Frame, LiveBook, LiveEvent, TokenTotals, read_appended, run_feed,
};

use crate::{
    PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
    format_date_tz, log_level, parse_tz, utc_now,
};

use super::parser::{
    GrokUsageEntry, ModelTimelines, grok_entry_key, grok_entry_to_loaded, record_model_event,
    turn_event_from_bytes, usage_line_from_bytes,
};
use super::paths::{data_dirs, discover_event_files, discover_usage_logs};

/// Follow Grok Build's unified usage log, resolving models from event files.
pub fn run_live(args: &LiveArgs) -> Result<()> {
    let mut state = GrokLiveState::new(&args.shared);
    if args.insights {
        state.book.enable_insights();
    }
    let dirs = data_dirs()
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    run_feed(args, "grok", &dirs, state)
}

impl Feed for GrokLiveState {
    fn read(&mut self, seed: bool, events: &mut Vec<LiveEvent>) -> Result<Frame<'_>> {
        self.refresh_today();
        for file in discover_event_files()?
            .into_iter()
            .chain(discover_usage_logs())
        {
            if seed {
                if let Ok(bytes) = fs::read(&file) {
                    self.feed_bytes(&file, &bytes, events);
                }
            } else if let Ok(meta) = fs::metadata(&file) {
                self.poll_file(&file, meta.len(), events);
            }
        }
        self.live = true;
        Ok(Frame {
            book: &self.book,
            burn: &mut self.burn,
            files: self.cursors.len(),
            time_labels: &[],
            stale: false,
        })
    }
}

#[derive(Clone, Copy)]
enum WatchedKind {
    Usage,
    Events,
}

struct GrokFileState {
    cursor: ByteCursor,
    kind: WatchedKind,
}

struct GrokLiveState {
    tz: Option<jiff::tz::TimeZone>,
    mode: crate::cli::CostMode,
    pricing: PricingMap,
    cursors: HashMap<PathBuf, GrokFileState>,
    timelines: ModelTimelines,
    seen: HashSet<String>,
    accepted: Vec<LiveEvent>,
    book: LiveBook,
    burn: Burn,
    live: bool,
}

impl GrokLiveState {
    fn new(shared: &SharedArgs) -> Self {
        let tz = parse_tz(shared.timezone.as_deref());
        let pricing = PricingMap::load_with_overrides(
            shared.offline,
            log_level() != Some(0),
            shared.pricing_overrides.iter(),
        );
        let today = format_date_tz(utc_now(), tz.as_ref());
        Self {
            tz,
            mode: shared.mode,
            pricing,
            cursors: HashMap::new(),
            timelines: HashMap::new(),
            seen: HashSet::new(),
            accepted: Vec::new(),
            book: LiveBook::new(today),
            burn: Burn::default(),
            live: false,
        }
    }

    fn feed_bytes(&mut self, path: &Path, bytes: &[u8], events: &mut Vec<LiveEvent>) {
        let kind = watched_kind(path);
        let mut usage_lines = Vec::new();
        let mut model_events = Vec::new();
        {
            let file = self
                .cursors
                .entry(path.to_path_buf())
                .or_insert_with(|| GrokFileState {
                    cursor: ByteCursor::default(),
                    kind,
                });
            file.cursor.feed(bytes, |line| match file.kind {
                WatchedKind::Events => {
                    if let Some(event) = turn_event_from_bytes(line) {
                        model_events.push(event);
                    }
                }
                WatchedKind::Usage => usage_lines.push(line.to_vec()),
            });
        }
        for (session_id, event) in model_events {
            record_model_event(&mut self.timelines, session_id, event);
        }
        for line in usage_lines {
            if let Some(entry) = usage_line_from_bytes(&line, &self.timelines) {
                self.accept_usage(entry, events);
            }
        }
    }

    fn poll_file(&mut self, path: &Path, size: u64, events: &mut Vec<LiveEvent>) {
        let position = self.cursors.get(path).map(|file| file.cursor.position());
        match position {
            None => {
                if let Ok(bytes) = fs::read(path) {
                    self.feed_bytes(path, &bytes, events);
                }
            }
            Some(position) if size < position => {
                self.cursors.remove(path);
                if let Ok(bytes) = fs::read(path) {
                    self.feed_bytes(path, &bytes, events);
                }
            }
            Some(position) if size > position => {
                if let Some(bytes) = read_appended(path, position) {
                    self.feed_bytes(path, &bytes, events);
                }
            }
            _ => {}
        }
    }

    fn accept_usage(&mut self, entry: GrokUsageEntry, events: &mut Vec<LiveEvent>) {
        if !self.seen.insert(grok_entry_key(&entry)) {
            return;
        }
        let loaded = grok_entry_to_loaded(entry, self.tz.as_ref(), self.mode, &self.pricing);
        let mut usage = loaded.data.message.usage;
        // Grok reports keep reasoning in extra_total_tokens; live folds it into
        // output so totalTokens and dashboard burn match the report totals.
        usage.output_tokens = usage
            .output_tokens
            .saturating_add(loaded.extra_total_tokens);
        let live_event = LiveEvent {
            timestamp_ms: loaded.timestamp.as_millis(),
            date: loaded.date,
            project: loaded.project,
            session_id: loaded.session_id,
            model: loaded.model,
            usage,
            cost: loaded.cost,
            agent: "grok",
        };
        self.book.add_contribution(&live_event);
        if self.live {
            self.burn
                .record(live_event.timestamp_ms, live_event.total_tokens());
        }
        self.book.push_recent(live_event.clone());
        self.accepted.push(live_event.clone());
        events.push(live_event);
    }

    fn refresh_today(&mut self) {
        let today = format_date_tz(utc_now(), self.tz.as_ref());
        if today == self.book.today {
            return;
        }
        let mut today_totals = TokenTotals::default();
        let mut model_totals = crate::fast::FxHashMap::<String, TokenTotals>::default();
        for event in &self.accepted {
            if event.date != today {
                continue;
            }
            today_totals.add(event.usage, event.cost);
            if let Some(model) = &event.model {
                model_totals
                    .entry(model.clone())
                    .or_default()
                    .add(event.usage, event.cost);
            }
        }
        self.book.today = today;
        self.book.today_totals = today_totals;
        self.book.model_totals = model_totals;
    }
}

fn watched_kind(path: &Path) -> WatchedKind {
    if path.file_name().and_then(|name| name.to_str()) == Some("events.jsonl") {
        WatchedKind::Events
    } else {
        WatchedKind::Usage
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use turbotokens_test_support::fs_fixture;

    use super::*;
    use crate::cli::CostMode;
    use turbotokens_adapter_common::live::{AlertState, AlertThresholds};

    fn live_state() -> GrokLiveState {
        let mut state = GrokLiveState::new(&SharedArgs {
            mode: CostMode::Calculate,
            timezone: Some("UTC".to_string()),
            offline: true,
            ..SharedArgs::default()
        });
        state.book.today = "2026-07-08".to_string();
        state
    }

    fn inference_line(
        session: &str,
        prompt: u64,
        cached: u64,
        completion: u64,
        reasoning: u64,
    ) -> String {
        format!(
            r#"{{"ts":"2026-07-08T07:10:13.766Z","src":"shell","sid":"{session}","msg":"shell.turn.inference_done","ctx":{{"loop_index":1,"prompt_tokens":{prompt},"cached_prompt_tokens":{cached},"completion_tokens":{completion},"reasoning_tokens":{reasoning}}}}}"#
        )
    }

    fn turn_started(session: &str, model: &str) -> String {
        format!(
            r#"{{"type":"turn_started","ts":"2026-07-08T07:00:00.000Z","session_id":"{session}","model_id":"{model}","turn_number":0}}"#
        )
    }

    #[test]
    fn maps_inference_done_with_the_active_turn_model() {
        let mut state = live_state();
        let mut events = Vec::new();
        state.feed_bytes(
            Path::new("/tmp/grok/sessions/ws/session-a/events.jsonl"),
            format!("{}\n", turn_started("session-a", "grok-4.5")).as_bytes(),
            &mut events,
        );
        assert!(events.is_empty());

        state.feed_bytes(
            Path::new("/tmp/grok/logs/unified.jsonl"),
            format!("{}\n", inference_line("session-a", 36_458, 32_876, 251, 99)).as_bytes(),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.session_id.as_ref(), "session-a");
        assert_eq!(event.project.as_ref(), "grok");
        assert_eq!(event.model.as_deref(), Some("grok-4.5"));
        assert_eq!(event.agent, "grok");
        assert_eq!(event.to_json()["agent"], "grok");
        assert_eq!(event.usage.input_tokens, 3_582);
        assert_eq!(event.usage.cache_read_input_tokens, 32_876);
        assert_eq!(event.usage.output_tokens, 251 + 99);
        assert_eq!(event.total_tokens(), 36_808);
        assert!((event.cost - 0.019_126_8).abs() < f64::EPSILON);
        assert_eq!(state.book.today_totals.total(), 36_808);
    }

    #[test]
    fn keeps_unknown_model_when_turn_events_are_missing() {
        let mut state = live_state();
        let mut events = Vec::new();
        state.feed_bytes(
            Path::new("/tmp/grok/logs/unified.jsonl"),
            format!("{}\n", inference_line("session-a", 10, 0, 2, 0)).as_bytes(),
            &mut events,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model.as_deref(), Some("unknown"));
        assert_eq!(events[0].usage.input_tokens, 10);
        assert_eq!(events[0].usage.output_tokens, 2);
    }

    #[test]
    fn buffers_a_partial_line_until_its_newline_arrives() {
        let path = Path::new("/tmp/grok/logs/unified.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let line = inference_line("session-a", 10, 0, 2, 0);
        let split = line.len() / 2;

        state.feed_bytes(path, line.as_bytes()[..split].as_ref(), &mut events);
        assert!(events.is_empty());

        state.feed_bytes(
            path,
            format!("{}\n", &line[split..]).as_bytes(),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        let cursor = state.cursors.get(path).unwrap();
        assert_eq!(cursor.cursor.offset as usize, line.len() + 1);
        assert!(cursor.cursor.tail.is_empty());
    }

    #[test]
    fn skips_non_usage_lines_and_duplicate_keys() {
        let path = Path::new("/tmp/grok/logs/unified.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let usage = inference_line("session-a", 10, 0, 2, 0);
        state.feed_bytes(
            path,
            format!("not json\n{usage}\n{usage}\n").as_bytes(),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        assert_eq!(state.book.today_totals.total(), 12);
    }

    #[test]
    fn picks_up_appends_through_poll_file() {
        let fixture = fs_fixture!({
            "logs/unified.jsonl": format!("{}\n", inference_line("session-a", 10, 0, 2, 0)),
        });
        let path = fixture.path("logs/unified.jsonl");
        let mut state = live_state();
        let mut events = Vec::new();
        let size = fs::metadata(&path).unwrap().len();
        state.poll_file(&path, size, &mut events);
        assert_eq!(events.len(), 1);

        use std::io::Write as _;
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", inference_line("session-b", 20, 0, 4, 1)).unwrap();
        let size = fs::metadata(&path).unwrap().len();
        state.poll_file(&path, size, &mut events);

        assert_eq!(events.len(), 2);
        assert_eq!(events[1].session_id.as_ref(), "session-b");
        assert_eq!(events[1].usage.output_tokens, 5);
        assert_eq!(state.book.today_totals.total(), 12 + 25);
    }

    #[test]
    fn fires_a_token_alert_once_when_todays_totals_cross() {
        let mut state = live_state();
        let mut alerts = AlertState::new(AlertThresholds {
            cost: None,
            tokens: Some(10),
        });
        let mut events = Vec::new();
        state.feed_bytes(
            Path::new("/tmp/grok/logs/unified.jsonl"),
            format!("{}\n", inference_line("session-a", 10, 0, 2, 0)).as_bytes(),
            &mut events,
        );

        let fired = state.book.check_alerts(&mut alerts);
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].metric,
            turbotokens_adapter_common::live::AlertMetric::Tokens
        );
        assert_eq!(fired[0].value, 12.0);
        assert!(state.book.check_alerts(&mut alerts).is_empty());
    }
}
