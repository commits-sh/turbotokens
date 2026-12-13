//! Read only the accounting columns. Current Hermes writes both session
//! balances and per-model balances. The former overlap the latter. See
//! NousResearch/hermes-agent, agent/insights.py::_compute_model_breakdown.
use super::parser::{HermesEntry, read_f64, read_session_row, timestamp_from_number};
use sqlite::{Connection, OpenFlags, State};
use std::{collections::BTreeMap, path::Path};

pub(super) struct Balance {
    pub raw: HermesEntry,
    pub key: String,
    pub seen: Option<i64>,
    pub covered: bool,
}

pub(super) type Ledger = BTreeMap<String, Vec<Balance>>;

pub(super) fn read(path: &Path) -> sqlite::Result<Ledger> {
    let db = Connection::open_with_flags(path, OpenFlags::new().with_read_only())?;
    db.execute("BEGIN")?;
    let modern = db
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_model_usage'")?
        .next()?
        == State::Row;
    let mut ledger = Ledger::new();
    if modern {
        read_models(&db, &mut ledger)?;
    }
    // Hermes records reasoning as a detail of output in the current model
    // ledger. Older session-only databases keep their original adapter contract.
    let columns = db.prepare("SELECT * FROM sessions LIMIT 0")?;
    let has = |field: &str| columns.column_names().iter().any(|name| name == field);
    // Some Hermes builds migrate the two tables independently. Only insert
    // known column expressions here, never names taken from the database.
    let column =
        |name: &'static str, fallback: &'static str| if has(name) { name } else { fallback };
    let model = if modern {
        "COALESCE(NULLIF(TRIM(model),''),'unknown')"
    } else {
        "model"
    };
    let filter = if modern {
        ""
    } else {
        " WHERE model IS NOT NULL AND TRIM(model) != ''"
    };
    let actual = match (modern, has("actual_cost_usd")) {
        (_, false) => "NULL",
        (true, true) => "NULLIF(actual_cost_usd,0)",
        _ => "actual_cost_usd",
    };
    let query = format!(
        "SELECT id, {model}, {}, started_at, {}, input_tokens, output_tokens,
                {}, {}, {}, {}, {actual} FROM sessions{filter}",
        column("billing_provider", "NULL"),
        column("message_count", "0"),
        column("cache_read_tokens", "0"),
        column("cache_write_tokens", "0"),
        if modern {
            "0"
        } else {
            column("reasoning_tokens", "0")
        },
        column("estimated_cost_usd", "NULL")
    );
    let mut sessions = db.prepare(query)?;
    while sessions.next()? == State::Row {
        let Some(mut raw) = read_session_row(&sessions) else {
            // A model row can be committed before the session counters.
            if let Ok(id) = sessions.read::<String, _>(0)
                && let Some(row) = ledger.get_mut(&id).and_then(|rows| rows.first_mut())
            {
                row.raw.message_count = sessions.read::<i64, _>(4).unwrap_or(0).max(0) as u64;
            }
            continue;
        };
        let rows = ledger.entry(raw.session_id.clone()).or_default();
        let key = format!("hermes:{}", raw.session_id);
        if rows.is_empty() {
            rows.push(Balance {
                raw,
                key,
                seen: None,
                covered: false,
            });
            continue;
        }
        // The session owns the message count. A switch of model does not
        // duplicate every message. Per-model auxiliary work can exceed the
        // main loop counters, so calculate a nonnegative residual per bucket.
        rows[0].raw.message_count = raw.message_count;
        raw.message_count = 0;
        let mut remainder = raw.cost_usd.unwrap_or_default();
        for row in rows.iter_mut() {
            let counters = row.raw.usage;
            let left = &mut raw.usage;
            left.input_tokens = left.input_tokens.saturating_sub(counters.input_tokens);
            left.output_tokens = left.output_tokens.saturating_sub(counters.output_tokens);
            left.cache_read_input_tokens = left
                .cache_read_input_tokens
                .saturating_sub(counters.cache_read_input_tokens);
            left.cache_creation_input_tokens = left
                .cache_creation_input_tokens
                .saturating_sub(counters.cache_creation_input_tokens);
            remainder = (remainder - row.raw.cost_usd.unwrap_or_default()).max(0.);
            row.covered |= raw.cost_usd.is_some_and(|amount| amount > 0.);
        }
        if remainder < 1e-12 {
            remainder = 0.;
        }
        let remaining_tokens = turbotokens_adapter_common::live::total_tokens(raw.usage);
        if remaining_tokens > 0 || remainder > 0. {
            let covered = raw.cost_usd.is_some_and(|cost| cost > 0.);
            raw.cost_usd = covered.then_some(remainder);
            if remaining_tokens == 0 {
                raw.model = "unattributed".to_owned();
            }
            rows.push(Balance {
                raw,
                key,
                seen: None,
                covered,
            });
        }
    }
    Ok(ledger)
}

fn read_models(db: &Connection, ledger: &mut Ledger) -> sqlite::Result<()> {
    let columns = db.prepare("SELECT * FROM session_model_usage LIMIT 0")?;
    let has = |field: &str| columns.column_names().iter().any(|name| name == field);
    if !["session_id", "model", "input_tokens", "output_tokens"]
        .iter()
        .all(|k| has(k))
    {
        return Ok(());
    }
    let provider = if has("billing_provider") {
        "u.billing_provider"
    } else {
        "''"
    };
    let reads = if has("cache_read_tokens") {
        "SUM(u.cache_read_tokens)"
    } else {
        "0"
    };
    let writes = if has("cache_write_tokens") {
        "SUM(u.cache_write_tokens)"
    } else {
        "0"
    };
    let actual = if has("actual_cost_usd") {
        "NULLIF(u.actual_cost_usd,0)"
    } else {
        "NULL"
    };
    let estimate = if has("estimated_cost_usd") {
        "u.estimated_cost_usd"
    } else {
        "NULL"
    };
    let seen = if has("last_seen") {
        "MAX(u.last_seen)"
    } else {
        "NULL"
    };
    let included = if has("cost_status") {
        "MIN(CASE WHEN u.cost_status='included' THEN 1 ELSE 0 END)"
    } else {
        "0"
    };
    // Do not select billing URLs, task labels, message content or workspace paths.
    let query = format!(
        "SELECT u.session_id, COALESCE(NULLIF(TRIM(u.model),''),'unknown'),
            {provider}, s.started_at, 0, SUM(u.input_tokens), SUM(u.output_tokens),
            {reads}, {writes}, 0,
            SUM(COALESCE({actual},{estimate})), NULL, {seen}, {included}
         FROM session_model_usage AS u JOIN sessions AS s ON u.session_id=s.id
         GROUP BY u.session_id,2,3 ORDER BY u.session_id,2,3"
    );
    let mut stmt = db.prepare(query)?;
    while stmt.next()? == State::Row {
        let Some(raw) = read_session_row(&stmt) else {
            continue;
        };
        let seen = read_f64(&stmt, 12)
            .and_then(timestamp_from_number)
            .map(|t| t.as_millis());
        let covered = stmt.read::<i64, _>(13)? == 1;
        // Provider aliases normalize to the same price but can have separate
        // balances. Preserve the original provider for this internal key.
        let provider = stmt.read::<String, _>(2).unwrap_or_default();
        let key = format!(
            "model:{}:{}:{}:{}:{}",
            raw.session_id.len(),
            raw.session_id,
            raw.model.len(),
            raw.model,
            provider
        );
        ledger
            .entry(raw.session_id.clone())
            .or_default()
            .push(Balance {
                raw,
                key,
                seen,
                covered,
            });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::Fixture;

    #[test]
    fn current_ledger_keeps_positive_estimates_and_counts_only_the_session_remainder() {
        let tmp = Fixture::new();
        let path = tmp.path("state.db");
        let db = sqlite::open(&path).unwrap();
        db.execute("
            CREATE TABLE sessions(id TEXT,model TEXT,billing_provider TEXT,started_at REAL,
                message_count INTEGER,input_tokens INTEGER,output_tokens INTEGER,cache_read_tokens INTEGER,
                cache_write_tokens INTEGER,reasoning_tokens INTEGER,estimated_cost_usd REAL,actual_cost_usd REAL);
            CREATE TABLE session_model_usage(session_id TEXT,model TEXT,billing_provider TEXT,
                input_tokens INTEGER,output_tokens INTEGER,cache_read_tokens INTEGER,cache_write_tokens INTEGER,
                reasoning_tokens INTEGER,estimated_cost_usd REAL,actual_cost_usd REAL,last_seen REAL,cost_status TEXT);
            INSERT INTO sessions VALUES ('s','a','provider',1800000000,3,100,40,20,10,15,0.45,NULL);
            INSERT INTO session_model_usage VALUES ('s','b','provider',50,10,15,0,3,0.20,0,1800000001,'estimated');
            INSERT INTO session_model_usage VALUES ('s','b','provider',15,10,5,5,4,0.08,0.05,1800000002,'actual');
        ").unwrap();
        let result = read(&path).unwrap();
        let rows = &result["s"];
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].raw.model, "b");
        assert_eq!(rows[0].raw.usage.input_tokens, 65);
        assert_eq!(rows[0].raw.usage.output_tokens, 20);
        assert_eq!(rows[0].raw.cost_usd, Some(0.25));
        assert_eq!(rows[0].raw.message_count, 3);
        assert_eq!(rows[0].seen, Some(1_800_000_002_000));
        assert_eq!(rows[1].raw.model, "a");
        assert_eq!(rows[1].raw.usage.input_tokens, 35);
        assert_eq!(rows[1].raw.usage.output_tokens, 20);
        assert_eq!(rows[1].raw.usage.cache_read_input_tokens, 0);
        assert_eq!(rows[1].raw.usage.cache_creation_input_tokens, 5);
        assert_eq!(rows[1].raw.message_count, 0);
        assert_eq!(rows[1].raw.cost_usd, Some(0.20));
        assert_eq!(rows[1].seen, None);
        assert!(rows.iter().all(|r| r.raw.reasoning_tokens == 0));
    }

    #[test]
    fn partial_migrations_preserve_session_totals_and_message_counts() {
        let tmp = Fixture::new();
        let p = tmp.path("state.db");
        let db = sqlite::open(&p).unwrap();
        db.execute(
            "
            CREATE TABLE sessions(id TEXT,model TEXT,started_at REAL,message_count INTEGER,
                input_tokens INTEGER,output_tokens INTEGER);
            CREATE TABLE session_model_usage(session_id TEXT,model TEXT,
                input_tokens INTEGER,output_tokens INTEGER,estimated_cost_usd REAL);
            INSERT INTO sessions VALUES ('s','a',1800000000,4,0,0),('t','c',1800000000,3,75,25);
            INSERT INTO session_model_usage VALUES ('s','b',13,5,0.20);
        ",
        )
        .unwrap();
        let result = read(&p).unwrap();
        assert_eq!(result["s"][0].raw.message_count, 4);
        assert_eq!(result["s"][0].raw.cost_usd, Some(0.20));
        assert_eq!(result["t"][0].raw.usage.input_tokens, 75);
        db.execute(
            "DROP TABLE session_model_usage; CREATE TABLE session_model_usage(session_id TEXT);",
        )
        .unwrap();
        assert_eq!(read(&p).unwrap()["t"][0].raw.usage.output_tokens, 25);
    }
}
