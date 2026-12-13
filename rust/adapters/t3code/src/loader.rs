use super::links::{Links, state_file};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    sync::Arc,
};
use turbotokens_adapter_claude as claude;
use turbotokens_adapter_codex as codex;
use turbotokens_adapter_common::live::snapshot::{Clock, Reader, Sample, SourceFile};
use turbotokens_core::{LoadedEntry, PricingMap, Result, cli::SharedArgs};

#[derive(Default)]
pub(super) struct LinkedReader {
    state: Option<SourceFile>,
    links: Links,
    claude: Vec<PathBuf>,
    codex: codex::SelectedFiles,
    aliases: HashMap<(&'static str, Arc<str>), Arc<str>>,
}

impl LinkedReader {
    pub fn counts(&self) -> (usize, usize) {
        (self.links.claude.len(), self.links.codex.len())
    }

    // Session labels are stable for this invocation only. No T3 or provider
    // identifiers, working directories, or project names are exported.
    fn label(&mut self, provider: &'static str, entry: &mut LoadedEntry) {
        let native = if provider == "codex" {
            super::links::codex_id(&entry.session_id).unwrap_or(&entry.session_id)
        } else {
            &entry.session_id
        };
        let ordinal = self.aliases.len() + 1;
        let session = self
            .aliases
            .entry((provider, Arc::from(native.to_ascii_lowercase())))
            .or_insert_with(|| Arc::from(format!("{provider}-{ordinal}")));
        entry.project = Arc::from(provider);
        entry.project_path = entry.project.clone();
        entry.session_id = session.clone();
        entry.data.session_id = Some(session.to_string());
        entry.data.request_id = None;
        // Neither provider guarantees a one-to-one mapping to user messages.
        entry.message_count = None;
        for label in [&mut entry.model, &mut entry.data.message.model] {
            if label
                .as_deref()
                .is_some_and(|name| !turbotokens_adapter_common::live::safe_model_label(name))
            {
                *label = None;
            }
        }
        if entry
            .missing_pricing_model
            .as_deref()
            .is_some_and(|name| !turbotokens_adapter_common::live::safe_model_label(name))
        {
            entry.missing_pricing_model = Some("unattributed".to_owned());
        }
    }
}

impl Reader for LinkedReader {
    const AGENT: &'static str = "t3code";
    const LABEL: &'static str = "T3-linked sessions · Claude Code and Codex";
    const PRICING: bool = true;
    fn files(&mut self) -> Result<Vec<SourceFile>> {
        let state = SourceFile::sqlite(state_file()?)?;
        if self.state.as_ref() != Some(&state) {
            self.links = Links::read(&state.path)?;
            self.state = Some(state);
        }
        self.claude = if self.links.claude.is_empty() {
            Vec::new()
        } else {
            claude::usage_files(
                &claude::claude_paths().map_err(|_| {
                    turbotokens_core::cli_error(
                        "Claude Code session directory unavailable. Check CLAUDE_CONFIG_DIR.",
                    )
                })?,
                None,
            )
            .into_iter()
            .filter(|file| self.links.includes_claude_file(file))
            .collect()
        };
        // Unrelated projection updates should not force a history reparse.
        let mut files = self
            .codex
            .refresh(&self.links.codex, super::links::codex_id)?;
        for path in &self.claude {
            files.push(SourceFile::file(path.clone())?);
        }
        Ok(files)
    }

    fn rows(
        &mut self,
        _: &[SourceFile],
        shared: &SharedArgs,
        pricing: &PricingMap,
    ) -> Result<Vec<Sample>> {
        let mut data = codex::selected_entries(&self.codex, shared, pricing)?;
        for row in &mut data {
            self.label("codex", &mut row.entry);
        }
        let mut occurrences = HashMap::<u64, usize>::new();
        for mut entry in claude::selected_entries(&self.claude, shared, pricing)? {
            let mut hasher = DefaultHasher::new();
            entry.session_id.hash(&mut hasher);
            entry.data.request_id.hash(&mut hasher);
            entry.data.message.id.hash(&mut hasher);
            if entry.data.message.id.is_none() && entry.data.request_id.is_none() {
                entry.timestamp.as_millis().hash(&mut hasher);
            }
            let key = hasher.finish();
            let n = occurrences.entry(key).or_default();
            *n += 1;
            entry.data.message.id = Some(format!("claude:{key:016x}:{n}"));
            self.label("claude", &mut entry);
            data.push(Sample {
                entry,
                clock: Clock::Turn,
            });
        }
        data.sort_by_key(|sample| sample.entry.timestamp);
        Ok(data)
    }
}
