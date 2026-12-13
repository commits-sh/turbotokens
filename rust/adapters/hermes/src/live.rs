use super::{loader::balances, paths::hermes_state_db_paths};
use turbotokens_adapter_common::live::snapshot::{self, Reader, Sample, SourceFile};
use turbotokens_core::{
    PricingMap, Result,
    cli::{LiveArgs, SharedArgs},
};

struct Sessions;
impl Reader for Sessions {
    const AGENT: &'static str = "hermes";
    const LABEL: &'static str = "Hermes · local session counters";
    const PRICING: bool = true;
    fn files(&mut self) -> Result<Vec<SourceFile>> {
        hermes_state_db_paths()?
            .into_iter()
            .map(SourceFile::sqlite)
            .collect()
    }
    fn rows(
        &mut self,
        files: &[SourceFile],
        shared: &SharedArgs,
        pricing: &PricingMap,
    ) -> Result<Vec<Sample>> {
        let paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        balances(&paths, shared, pricing, true)
    }
}

pub fn run_live(args: &LiveArgs) -> Result<()> {
    snapshot::run(args, Sessions)
}
