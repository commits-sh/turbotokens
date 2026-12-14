use crate::{loader, parser::Receipt, receipt_files};
use std::{collections::HashMap, path::PathBuf};
use turbotokens_adapter_common::{
    filter_loaded_entries_by_date,
    live::snapshot::{self, Clock, Reader, Sample, SourceFile, Stamp},
};
use turbotokens_core::{
    PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
};

#[derive(Default)]
struct Receipts {
    cache: HashMap<PathBuf, (Stamp, Vec<Receipt>)>,
}

impl Reader for Receipts {
    const AGENT: &'static str = "openrouter";
    const LABEL: &'static str = "Codie · OpenRouter receipts";
    const RECORDED_CHARGES: bool = true;

    fn files(&mut self) -> Result<Vec<SourceFile>> {
        receipt_files()?.into_iter().map(SourceFile::file).collect()
    }

    fn rows(
        &mut self,
        files: &[SourceFile],
        shared: &SharedArgs,
        _: &PricingMap,
    ) -> Result<Vec<Sample>> {
        let mut next = HashMap::new();
        let records = files.iter().map(|file| {
            let rows = match self.cache.remove(&file.path) {
                Some((old, rows)) if file.stamp == old => rows,
                _ => loader::read_file(&file.path)?,
            };
            next.insert(file.path.clone(), (file.stamp.clone(), rows.clone()));
            Ok(rows)
        });
        let (mut entries, _) = loader::combine(shared, records)?;
        // Resolve generation conflicts before filtering by the receipt's local date.
        filter_loaded_entries_by_date(&mut entries, shared);
        self.cache = next;
        Ok(entries
            .into_iter()
            .map(|entry| Sample {
                entry,
                clock: Clock::Turn,
            })
            .collect())
    }
}

pub fn run_live(args: &LiveArgs) -> Result<()> {
    snapshot::run(args, Receipts::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::receipt;
    use std::io::Write;
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};

    #[test]
    fn raw_dates_apply_to_seed_appends_and_imports_in_the_selected_zone() {
        let line = |id, timestamp: &str| {
            let mut row = receipt(id, Some(0.125));
            row["timestamp"] = timestamp.into();
            format!("{row}\n")
        };
        let before = line('a', "2026-12-12T07:59:59Z");
        let first = line('b', "2026-12-12T08:00:00Z");
        let tmp = fs_fixture!({"2026-12-12.jsonl": format!("{before}{first}")});
        let _env = EnvVarsGuard::set_many([(
            "OPENROUTER_USAGE_DIR",
            Some(tmp.root().as_os_str().to_os_string()),
        )]);
        let mut reader = Receipts::default();
        let mut generations = |args: &SharedArgs| {
            let files = reader.files().unwrap();
            reader
                .rows(&files, args, &PricingMap::default())
                .unwrap()
                .into_iter()
                .map(|sample| sample.entry.session_id.to_string())
                .collect::<Vec<_>>()
        };
        let day = SharedArgs {
            timezone: Some("America/Los_Angeles".into()),
            since: Some("20261212".into()),
            until: Some("20261212".into()),
            ..Default::default()
        };
        assert_eq!(generations(&day), ["b".repeat(64)]);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(tmp.path("2026-12-12.jsonl"))
            .unwrap();
        let early = line('c', "2026-12-12T07:00:00Z");
        let noon = line('d', "2026-12-12T20:00:00Z");
        write!(file, "{early}{noon}").unwrap();
        assert_eq!(generations(&day), ["b".repeat(64), "d".repeat(64)]);

        let last = line('e', "2026-12-13T07:59:59.999Z");
        let after = line('f', "2026-12-13T08:00:00Z");
        let _ = tmp.write_file("2026-12-13.jsonl", format!("{last}{after}"));
        assert_eq!(
            generations(&day),
            ["b".repeat(64), "d".repeat(64), "e".repeat(64)]
        );
        assert_eq!(generations(&SharedArgs::default()).len(), 6);
    }
}
