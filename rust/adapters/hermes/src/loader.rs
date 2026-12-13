use super::{ledger, parser::to_loaded_entry, paths::hermes_state_db_paths};
use crate::{LoadedEntry, PricingMap, Result, cli::SharedArgs, read_files_parallel};
use std::{collections::HashSet, path::PathBuf};
use turbotokens_adapter_common::live::snapshot::{Clock, Sample};

pub fn load_entries(shared: &SharedArgs, pricing: &PricingMap) -> Result<Vec<LoadedEntry>> {
    crate::progress::track_usage_load(
        crate::progress::UsageLoadAgent("Hermes"),
        shared.json,
        || {
            Ok(balances(&hermes_state_db_paths()?, shared, pricing, false)?
                .into_iter()
                .map(|sample| sample.entry)
                .collect())
        },
    )
}

pub(super) fn balances(
    paths: &[PathBuf],
    shared: &SharedArgs,
    pricing: &PricingMap,
    strict: bool,
) -> Result<Vec<Sample>> {
    let tz = crate::parse_tz(shared.timezone.as_deref());
    let loaded = read_files_parallel(paths, shared.single_thread, ledger::read);
    let mut entries = Vec::new();
    let mut seen_sessions = HashSet::new();
    for result in loaded {
        let db = match result {
            Ok(db) => db,
            Err(err) if strict => {
                return Err(crate::cli_error(format!(
                    "Could not read Hermes usage. {err}"
                )));
            }
            Err(err) => {
                crate::debug_log(shared, format!("Could not read Hermes usage. {err}"));
                continue;
            }
        };
        for (id, rows) in db {
            if !seen_sessions.insert(id) {
                continue;
            }
            for row in rows {
                let mut entry = to_loaded_entry(row.raw, tz.as_ref(), pricing);
                if row.covered {
                    // Never layer a price-list estimate on a recorded total.
                    entry.cost = entry.data.cost_usd.unwrap_or_default();
                    entry.missing_pricing_model = None;
                }
                entry.data.message.id = Some(row.key);
                entries.push(Sample {
                    entry,
                    clock: Clock::Counter(row.seen),
                });
            }
        }
    }
    entries.sort_by_key(|sample| sample.entry.timestamp);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use turbotokens_test_support::fs_fixture;

    fn create_state_db(path: &Path) {
        let db = sqlite::open(path).unwrap();
        db.execute(
            "
                CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    source TEXT NOT NULL,
                    model TEXT,
                    started_at REAL NOT NULL,
                    message_count INTEGER DEFAULT 0,
                    input_tokens INTEGER DEFAULT 0,
                    output_tokens INTEGER DEFAULT 0,
                    cache_read_tokens INTEGER DEFAULT 0,
                    cache_write_tokens INTEGER DEFAULT 0,
                    reasoning_tokens INTEGER DEFAULT 0,
                    billing_provider TEXT,
                    estimated_cost_usd REAL,
                    actual_cost_usd REAL
                );
            ",
        )
        .unwrap();
    }

    #[test]
    fn loads_billable_hermes_sessions_from_state_db() {
        let fixture = fs_fixture!({});
        let db_path = fixture.path("state.db");
        create_state_db(&db_path);
        let db = sqlite::open(&db_path).unwrap();
        let mut statement = db
            .prepare(
                "
                    INSERT INTO sessions (
                        id, source, model, started_at, message_count,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens,
                        billing_provider, estimated_cost_usd, actual_cost_usd
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                ",
            )
            .unwrap();
        statement.bind((1, "session-1")).unwrap();
        statement.bind((2, "cli")).unwrap();
        statement.bind((3, "claude-sonnet-4-20250514")).unwrap();
        statement.bind((4, 1_750_000_000.25)).unwrap();
        statement.bind((5, 42_i64)).unwrap();
        statement.bind((6, 1200_i64)).unwrap();
        statement.bind((7, 300_i64)).unwrap();
        statement.bind((8, 50_i64)).unwrap();
        statement.bind((9, 20_i64)).unwrap();
        statement.bind((10, 10_i64)).unwrap();
        statement.bind((11, "anthropic")).unwrap();
        statement.bind((12, 0.12)).unwrap();
        statement.bind((13, 0.34)).unwrap();
        statement.next().unwrap();

        let pricing = PricingMap::load_embedded();
        let shared = SharedArgs {
            timezone: Some("UTC".to_string()),
            ..SharedArgs::default()
        };
        let tz = crate::parse_tz(shared.timezone.as_deref());
        let entries = ledger::read(&db_path)
            .unwrap()
            .into_values()
            .flatten()
            .map(|row| to_loaded_entry(row.raw, tz.as_ref(), &pricing))
            .collect::<Vec<_>>();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].date, "2025-06-15");
        assert_eq!(entries[0].session_id.as_ref(), "session-1");
        assert_eq!(
            entries[0].model.as_deref(),
            Some("claude-sonnet-4-20250514")
        );
        assert_eq!(entries[0].data.message.usage.input_tokens, 1200);
        assert_eq!(entries[0].data.message.usage.output_tokens, 300);
        assert_eq!(
            entries[0].data.message.usage.cache_creation_input_tokens,
            20
        );
        assert_eq!(entries[0].data.message.usage.cache_read_input_tokens, 50);
        assert_eq!(entries[0].extra_total_tokens, 10);
        assert_eq!(entries[0].message_count, Some(42));
        assert_eq!(entries[0].cost, 0.34);
    }
}
