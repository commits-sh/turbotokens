//! A derived view can select sessions by native ID without maintaining a
//! second token parser, fork detector or pricing implementation.
use crate::{
    CodexModelUsage, CodexTokenUsageEvent,
    aggregate::{add_model_usage, codex_event_key},
    calculate_codex_model_cost, codex_model_missing_pricing, merge_codex_service_tiers,
    non_cached_input_tokens,
    parser::{codex_session_id, visit_timed_file},
    paths::{codex_usage_sources, collect_deduped_codex_usage_files},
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
    linked: HashMap<PathBuf, (SourceFile, Option<String>)>,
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
                let parent = match self.linked.get(path) {
                    Some((old, parent)) if old == &source => parent.clone(),
                    _ => super::replay::fork_parent(path),
                };
                if let Some(id) = &parent {
                    parents.insert(id.to_ascii_lowercase());
                }
                sources.push(source.clone());
                linked.insert(path.clone(), (source, parent));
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
    let mut events = Vec::<(CodexTokenUsageEvent, bool)>::new();
    let mut indexes = HashMap::<_, usize>::new();
    for group in &files.groups {
        for path in group.files.iter().filter(|p| files.linked.contains_key(*p)) {
            visit_timed_file(
                &group.dir,
                path,
                replay.replay_prefix(path),
                |mut event, timed| {
                    let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
                        return Ok(());
                    };
                    let Some(raw) = event.model.as_deref().filter(|s| !s.is_empty()) else {
                        return Ok(());
                    };
                    let model = model_aliases::resolve_model_name(raw).into_owned();
                    let key = codex_event_key(&event, timestamp, &model, AgentReportKind::Daily);
                    if let Some(index) = indexes.get(&key) {
                        let (retained, known_time) = &mut events[*index];
                        retained.service_tier =
                            merge_codex_service_tiers(retained.service_tier, event.service_tier);
                        *known_time |= timed;
                    } else {
                        indexes.insert(key, events.len());
                        event.model = Some(model);
                        events.push((event, timed));
                    }
                    Ok(())
                },
            )?;
        }
    }
    let mut entries = Vec::with_capacity(events.len());
    let tz = parse_tz(shared.timezone.as_deref());
    let speed = resolve_codex_speed(CodexSpeed::Auto);
    for (event, timed) in events {
        let Some(timestamp) = parse_ts_timestamp(&event.timestamp) else {
            continue;
        };
        let Some(model) = event.model.clone() else {
            continue;
        };
        let key = codex_event_key(&event, timestamp, &model, AgentReportKind::Daily);
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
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
