//! A derived view can select sessions by native ID without maintaining a
//! second token parser, fork detector or pricing implementation.
use crate::{
    CodexModelUsage,
    aggregate::{add_model_usage, codex_event_key},
    calculate_codex_model_cost, codex_model_missing_pricing,
    loader::dedupe_codex_events,
    non_cached_input_tokens,
    parser::{codex_session_id, visit_timed_file},
    paths::{codex_usage_sources, collect_deduped_codex_usage_files},
    replay::CodexReplayPlan,
    resolve_codex_speed,
};
use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
};
use turbotokens_adapter_common::{
    live::snapshot::{Clock, Sample},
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
}
impl SelectedFiles {
    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.groups.iter().flat_map(|group| group.files.iter())
    }
}

pub fn selected_files(include: impl Fn(&str) -> bool) -> Result<SelectedFiles> {
    let mut groups = collect_deduped_codex_usage_files(&codex_usage_sources()?);
    for group in &mut groups {
        group
            .files
            .retain(|p| include(&codex_session_id(&group.dir, p)));
    }
    Ok(SelectedFiles { groups })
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
    let mut events = vec![];
    let mut undated = HashSet::new();
    for group in &files.groups {
        for path in &group.files {
            visit_timed_file(
                &group.dir,
                path,
                replay.replay_prefix(path),
                |event, timed| {
                    if !timed && let Some(timestamp) = parse_ts_timestamp(&event.timestamp) {
                        undated.insert(codex_event_key(
                            &event,
                            timestamp,
                            event.model.as_deref().unwrap_or_default(),
                            AgentReportKind::Daily,
                        ));
                    }
                    events.push(event);
                    Ok(())
                },
            )?;
        }
    }
    dedupe_codex_events(&mut events);
    let mut entries = Vec::with_capacity(events.len());
    let tz = parse_tz(shared.timezone.as_deref());
    let speed = resolve_codex_speed(CodexSpeed::Auto);
    for event in events {
        let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
            continue;
        };
        let Some(raw) = event.model.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let key = codex_event_key(&event, timestamp, raw, AgentReportKind::Daily);
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let clock = if undated.contains(&key) {
            Clock::FileDay
        } else {
            Clock::Turn
        };
        let model = model_aliases::resolve_model_name(raw).into_owned();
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
