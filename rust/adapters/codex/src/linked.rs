//! A derived view can select sessions by native ID without maintaining a
//! second token parser, fork detector or pricing implementation.
use crate::{
    CodexModelUsage, CodexTokenUsageEvent,
    aggregate::{add_model_usage, codex_event_key},
    calculate_codex_model_cost, codex_model_missing_pricing, non_cached_input_tokens,
    parser::{ReadMode, codex_session_id, visit_timed_file},
    paths::{codex_usage_sources, collect_deduped_codex_usage_files},
    positions::Position,
    replay::CodexReplayPlan,
    resolve_codex_speed,
};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
};
use turbotokens_adapter_common::{
    live::snapshot::{Clock, Sample, SourceFile},
    recorded::RecordedTurn,
};
use turbotokens_core::{
    PricingMap, Result, TokenUsageRaw,
    cli::{AgentReportKind, CodexSpeed, SharedArgs},
    format_date_tz, model_aliases, parse_ts_timestamp, parse_tz,
};

#[derive(Default)]
pub struct SelectedFiles {
    groups: Vec<super::paths::CodexUsageFileGroup>,
    linked: HashMap<PathBuf, (SourceFile, Vec<String>)>,
}

impl SelectedFiles {
    // Locate only explicitly linked files and the exact parents named in
    // their fork metadata. Parents supply replay prefixes but never add rows.
    pub fn refresh(
        &mut self,
        selected: &HashSet<String>,
        native_id: fn(&str) -> Option<&str>,
    ) -> Result<Vec<SourceFile>> {
        if selected.is_empty() {
            *self = Self::default();
            return Ok(Vec::new());
        }
        let mut groups = collect_deduped_codex_usage_files(&codex_usage_sources()?);
        let mut linked = HashMap::new();
        let mut sources = Vec::new();
        let mut parents = HashSet::new();
        for group in &groups {
            for path in &group.files {
                let name = codex_session_id(&group.dir, path);
                if !native_id(&name).is_some_and(|id| selected.contains(&id.to_ascii_lowercase())) {
                    continue;
                }
                let source = SourceFile::file(path.clone())?;
                let fork_parents = match self.linked.get(path) {
                    Some((old, ids)) if old == &source => ids.clone(),
                    _ => super::replay::fork_parents(path),
                };
                for id in &fork_parents {
                    parents.insert(id.to_ascii_lowercase());
                }
                sources.push(source.clone());
                linked.insert(path.clone(), (source, fork_parents));
            }
        }
        for group in &mut groups {
            group.files.retain(|path| {
                linked.contains_key(path)
                    || (!parents.is_empty()
                        && native_id(&codex_session_id(&group.dir, path))
                            .is_some_and(|id| parents.contains(&id.to_ascii_lowercase())))
            });
            for path in group.files.iter().filter(|p| !linked.contains_key(*p)) {
                sources.push(SourceFile::file(path.clone())?.as_dependency());
            }
        }
        self.groups = groups;
        self.linked = linked;
        Ok(sources)
    }
}

pub fn selected_entries(
    files: &SelectedFiles,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<Vec<Sample>> {
    let replay = CodexReplayPlan::new(
        files
            .groups
            .iter()
            .map(|g| (g.dir.as_path(), g.files.as_slice())),
        shared.single_thread,
    );
    let entries = selected_entries_once(files, shared, pricing, &replay)?;
    replay.check_version()?;
    Ok(entries)
}

fn selected_entries_once(
    files: &SelectedFiles,
    shared: &SharedArgs,
    pricing: &PricingMap,
    replay: &CodexReplayPlan,
) -> Result<Vec<Sample>> {
    let mut events = Vec::<(CodexTokenUsageEvent, Position, bool)>::new();
    let mut indexes = crate::positions::Positions::<_, usize>::default();
    for group in &files.groups {
        for path in group.files.iter().filter(|p| files.linked.contains_key(*p)) {
            visit_timed_file(
                &group.dir,
                path,
                replay,
                ReadMode::Report,
                |mut event, position, timed| {
                    let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
                        return Ok(());
                    };
                    let Some(raw) = event.model.as_deref().filter(|s| !s.is_empty()) else {
                        return Ok(());
                    };
                    let model = model_aliases::resolve_model_name(raw).into_owned();
                    let key = codex_event_key(&event, timestamp, &model, AgentReportKind::Daily);
                    let next = events.len();
                    let (index, added, tier) = indexes.record(
                        key,
                        position,
                        event.service_tier,
                        || next,
                        |index, tier| {
                            if let Some((previous, _, _)) = events.get_mut(*index) {
                                previous.service_tier = tier;
                            }
                        },
                    );
                    if !added {
                        events[*index].2 |= timed;
                    } else {
                        event.service_tier = tier;
                        event.model = Some(model);
                        events.push((event, position, timed));
                    }
                    Ok(())
                },
            )?;
        }
    }
    drop(indexes);
    let mut entries = Vec::with_capacity(events.len());
    let tz = parse_tz(shared.timezone.as_deref());
    let speed = resolve_codex_speed(CodexSpeed::Auto);
    let mut emitted = HashSet::new();
    for (event, position, timed) in events {
        let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
            continue;
        };
        let Some(model) = event.model.clone() else {
            continue;
        };
        let key = codex_event_key(&event, timestamp, &model, AgentReportKind::Daily);
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        // Preserve existing IDs. Only previously collapsed turns need a suffix.
        if !emitted.insert(hasher.finish()) {
            position.counter.hash(&mut hasher);
            if !emitted.insert(hasher.finish()) {
                position.origin.hash(&mut hasher);
            }
        }
        let clock = if !timed { Clock::FileDay } else { Clock::Turn };
        let mut request = CodexModelUsage::default();
        add_model_usage(&mut request, &event, &model, true);
        let cost = calculate_codex_model_cost(&model, &request, pricing, speed);
        let mut entry = RecordedTurn {
            source: "codex",
            timestamp,
            model: model.clone(),
            date: format_date_tz(timestamp, tz.as_ref()),
            session: event.session_id,
            id: format!("codex:{:016x}", hasher.finish()),
            cost: None,
            usage: TokenUsageRaw {
                input_tokens: non_cached_input_tokens(
                    event.input_tokens,
                    event.cached_input_tokens,
                ),
                cache_read_input_tokens: event.cached_input_tokens,
                output_tokens: event.output_tokens,
                ..Default::default()
            },
        }
        .into_entry();
        entry.cost = cost;
        entry.missing_pricing_model =
            codex_model_missing_pricing(&model, &request, pricing).then_some(model);
        entries.push(Sample { entry, clock });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::fs_fixture;

    #[test]
    fn linked_turn_ids_distinguish_advancing_counters_with_equal_last_usage() {
        let row = |n: u64| {
            serde_json::json!({
                "timestamp": "2026-07-27T18:00:00.123Z", "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "model": "gpt-5",
                    "last_token_usage": {"input_tokens": 120, "output_tokens": 10},
                    "total_token_usage": {"input_tokens": 120 * n, "output_tokens": 10 * n}
                }}
            })
            .to_string()
        };
        let history = [row(1), row(2), row(2)].join("\n");
        // The copy with no cumulative evidence arrives first. It cannot
        // erase the distinction between two proven advances in the full log.
        let mut copy: serde_json::Value = serde_json::from_str(&row(1)).unwrap();
        copy["payload"]["info"]
            .as_object_mut()
            .unwrap()
            .remove("total_token_usage");
        let rollout = |id: &str, opened: u64| {
            let meta = serde_json::json!({"type":"session_meta","payload":{
                "id":id,"timestamp":opened
            }});
            format!("{meta}\n{history}")
        };
        let a = rollout("session-a", 1_780_000_001);
        let b = rollout("session-b", 1_780_000_002);
        let c = rollout("session-c", 1_780_000_003);
        let fixture = fs_fixture!({
            "sessions/last.jsonl": copy.to_string(),
            "sessions/a.jsonl": &a,
            "sessions/copy.jsonl": &a,
            "sessions/b.jsonl": &b,
            "sessions/c.jsonl": &c,
        });
        let paths = vec![
            fixture.path("sessions/last.jsonl"),
            fixture.path("sessions/a.jsonl"),
            fixture.path("sessions/copy.jsonl"),
            fixture.path("sessions/b.jsonl"),
            fixture.path("sessions/c.jsonl"),
        ];
        let files = SelectedFiles {
            linked: paths
                .iter()
                .map(|path| {
                    (
                        path.clone(),
                        (SourceFile::file(path.clone()).unwrap(), Vec::new()),
                    )
                })
                .collect(),
            groups: vec![crate::paths::CodexUsageFileGroup {
                dir: fixture.path("sessions"),
                files: paths,
            }],
        };
        let rows =
            selected_entries(&files, &SharedArgs::default(), &PricingMap::default()).unwrap();
        assert_eq!(rows.len(), 6);
        let ids = rows
            .iter()
            .map(|row| &row.entry.data.message.id)
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), rows.len());
    }
}
