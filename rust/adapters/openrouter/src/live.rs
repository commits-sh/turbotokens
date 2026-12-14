use crate::{loader, parser::Receipt, receipt_files};
use std::{collections::HashMap, path::PathBuf};
use turbotokens_adapter_common::live::snapshot::{self, Clock, Reader, Sample, SourceFile, Stamp};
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
        let (entries, _) = loader::combine(shared, records)?;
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
