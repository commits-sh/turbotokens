use crate::{export_path, load};
use turbotokens_adapter_common::live::snapshot::{self, Clock, Reader, Sample, SourceFile};
use turbotokens_core::{
    PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
    cli_error,
};

struct Export;

impl Reader for Export {
    const AGENT: &'static str = "grokbot";
    const LABEL: &'static str = "Grok Bot · local CSV snapshot";

    fn group(event: &turbotokens_adapter_common::live::LiveEvent) -> std::sync::Arc<str> {
        std::sync::Arc::from(format!("{}@{}", event.session_id, event.timestamp_ms))
    }

    fn files(&mut self) -> Result<Vec<SourceFile>> {
        let path = export_path()
            .ok_or_else(|| cli_error("Set GROK_BOT_USAGE_CSV to one Cursor usage CSV export."))?;
        Ok(vec![SourceFile::file(path)?])
    }

    fn rows(
        &mut self,
        _: &[SourceFile],
        shared: &SharedArgs,
        _: &PricingMap,
    ) -> Result<Vec<Sample>> {
        Ok(load(shared)?
            .into_iter()
            .map(|entry| {
                let clock = if entry.data.timestamp.len() == 10 {
                    Clock::DateOnly
                } else {
                    Clock::Turn
                };
                Sample { entry, clock }
            })
            .collect())
    }
}

pub fn run_live(args: &LiveArgs) -> Result<()> {
    snapshot::run(args, Export)
}
