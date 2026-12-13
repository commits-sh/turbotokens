//! Cursor usage exports can contain commas, doubled quotes, and newlines in
//! unrelated text fields. Parse one record at a time. Retain only usage fields.
use std::collections::HashMap;

use jiff::{civil::Date, tz::TimeZone};
use turbotokens_adapter_common::recorded::RecordedTurn;
use turbotokens_core::{
    LoadedEntry, Result, TimestampMs, TokenUsageRaw, cli_error, format_date_tz, parse_ts_timestamp,
};

const FIELDS: [&str; 8] = [
    "Date",
    "Model",
    "Input (w/ Cache Write)",
    "Input (w/o Cache Write)",
    "Cache Read",
    "Output Tokens",
    "Total Tokens",
    "Cost",
];

fn parse_csv(data: &str, mut process: impl FnMut(&[String]) -> Result<()>) -> Result<()> {
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut closed = false;
    let mut it = data.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(ch) = it.next() {
        if quoted {
            match ch {
                '"' if it.next_if_eq(&'"').is_some() => field.push('"'),
                '"' => {
                    quoted = false;
                    closed = true;
                }
                _ => field.push(ch),
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() && !closed => quoted = true,
            ',' | '\r' | '\n' => {
                closed = false;
                row.push(std::mem::take(&mut field));
                if ch != ',' {
                    if ch == '\r' {
                        it.next_if_eq(&'\n');
                    }
                    if row.iter().any(|s| !s.trim().is_empty()) {
                        process(&row)?;
                    }
                    row.clear();
                }
            }
            ' ' | '\t' if closed => {}
            _ if closed || ch == '"' => return Err(cli_error("Unexpected quote in Grok Bot CSV.")),
            _ => field.push(ch),
        }
    }
    if quoted {
        return Err(cli_error("Incomplete quoted field in Grok Bot CSV."));
    }
    if closed || !field.is_empty() || !row.is_empty() {
        row.push(field);
        process(&row)?;
    }
    Ok(())
}

fn is_grok_bot(model: &str) -> bool {
    if matches!(model, "grok-bot" | "grokbot" | "grok bot") {
        return true;
    }
    ["grok bot.", "grok-bot.", "bot.", "grok-bot-", "bot-"]
        .iter()
        .any(|prefix| {
            model.strip_prefix(prefix).is_some_and(|slot| {
                !slot.is_empty()
                    && slot.len() <= 96
                    && slot
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    && !slot.split(['-', '.', '_']).any(|part| part == "ops")
            })
        })
}

fn number(text: &str) -> Option<u64> {
    let mut parts = text.split(',');
    let first = parts.next()?;
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut value = first.parse::<u64>().ok()?;
    for group in parts {
        if first.len() > 3 || group.len() != 3 || !group.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value = value.checked_mul(1000)?.checked_add(group.parse().ok()?)?;
    }
    Some(value)
}

fn cost(text: &str) -> Option<f64> {
    let text = text.strip_prefix('$').unwrap_or(text).trim();
    let (whole, decimal) = text.split_once('.').unwrap_or((text, ""));
    if !whole.is_empty() {
        number(whole)?;
    }
    if !decimal.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn parse_date(text: &str, tz: &TimeZone) -> Option<(TimestampMs, String, bool)> {
    if text.len() == 10 {
        // Day-only exports have no event time. Preserve the named day in
        // every time zone and never use this synthetic noon to infer activity.
        let day: Date = text.parse().ok()?;
        let noon = day.at(12, 0, 0, 0).to_zoned(tz.clone()).ok()?;
        return Some((
            TimestampMs::from_millis(noon.timestamp().as_millisecond()),
            day.to_string(),
            false,
        ));
    }
    let instant = parse_ts_timestamp(text)?;
    Some((instant, format_date_tz(instant, Some(tz)), true))
}

pub(crate) fn load(data: &str, tz: &TimeZone) -> Result<Vec<LoadedEntry>> {
    let mut header = None;
    let mut entries = Vec::new();
    let mut seen = HashMap::<String, usize>::new();
    let mut record = 0;
    parse_csv(data, |fields| {
        record += 1;
        let invalid = || {
            cli_error(format!(
                "Invalid Grok Bot usage in CSV record {record}. Check the export format and token totals."
            ))
        };
        let Some((cols, width)): Option<([usize; 8], usize)> = header else {
            let mut cols = [0; 8];
            for (i, name) in FIELDS.iter().enumerate() {
                let mut matches = fields.iter().enumerate().filter(|(_, f)| f.trim() == *name);
                cols[i] = matches
                    .next()
                    .ok_or_else(|| cli_error(format!("Missing Grok Bot CSV column {name}.")))?
                    .0;
                if matches.next().is_some() {
                    return Err(cli_error(format!("Repeated Grok Bot CSV column {name}.")));
                }
            }
            header = Some((cols, fields.len()));
            return Ok(());
        };
        if fields.len() != width {
            return Err(invalid());
        }
        let f = |i: usize| fields[cols[i]].trim();
        let model = f(1).to_ascii_lowercase();
        if !is_grok_bot(&model) {
            return Ok(());
        }
        let (timestamp, date, timed) = parse_date(f(0), tz).ok_or_else(invalid)?;
        let [with_write, input, read, output, total] = [2, 3, 4, 5, 6].map(|i| number(f(i)));
        let input = input.ok_or_else(invalid)?;
        let read = read.ok_or_else(invalid)?;
        let output = output.ok_or_else(invalid)?;
        let with_write = with_write.ok_or_else(invalid)?;
        let write = with_write.checked_sub(input).ok_or_else(invalid)?;
        let total = total.ok_or_else(invalid)?;
        if with_write
            .checked_add(read)
            .and_then(|n| n.checked_add(output))
            != Some(total)
        {
            return Err(invalid());
        }
        let charge = cost(f(7));
        if total == 0 && charge.unwrap_or_default() == 0.0 {
            return Ok(());
        }
        // This export has no generation ID. Preserve independent equal rows
        // in one snapshot and keep identity stable across changes in row order.
        let key = format!(
            "{model}:{}:{timed}:{input}:{write}:{read}:{output}",
            timestamp.as_millis()
        );
        let n = seen.entry(key.clone()).or_default();
        *n += 1;
        let mut entry = RecordedTurn {
            source: "grokbot",
            session: format!("{date}/{model}"),
            id: format!("{key}:{n}"),
            model,
            timestamp,
            date,
            cost: charge,
            usage: TokenUsageRaw {
                input_tokens: input,
                output_tokens: output,
                cache_creation_input_tokens: write,
                cache_read_input_tokens: read,
                ..Default::default()
            },
        }
        .into_entry();
        if !timed {
            entry.data.timestamp.clone_from(&entry.date);
        }
        entries.push(entry);
        Ok(())
    })?;
    if header.is_none() {
        return Err(cli_error("Grok Bot CSV has no header."));
    }
    entries.sort_by_key(|entry| entry.timestamp);
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn product_slots_only() {
        for name in [
            "grok-bot",
            "grokbot",
            "grok bot",
            "grok bot.cua",
            "bot.chat",
            "grok-bot.cua",
            "grok-bot-automation",
            "bot-task",
        ] {
            assert!(is_grok_bot(name), "{name}");
        }
        for name in [
            "grok",
            "grok-code-fast",
            "bot.",
            "bot.ops",
            "bot.ops.run",
            "grok-bot.ops.extra",
            "grok-bot-foo-ops-v2",
            "other",
            "bot-ops-abc",
            "grok-bot-xyz-ops",
            "grok-bot-ops",
            "bot-/private/name",
        ] {
            assert!(!is_grok_bot(name), "{name}");
        }
    }

    #[test]
    fn rejects_ambiguous_and_incomplete_exports() {
        let header = FIELDS.join(",");
        for tail in [
            "",
            "2026-12-12,grokbot,50,100,200,20,270,0",
            "2026-12-12,grokbot,150,100,200,20,12,0",
            "2026-12-12,grokbot,150,100,200,20,370,\"incomplete",
            "bad,grokbot,150,100,200,20,370,0",
            "2026-12-12,grokbot,18446744073709551615,1,1,0,0,0",
        ] {
            let csv = if tail.is_empty() {
                "Date,Model".to_string()
            } else {
                format!("{header}\n{tail}")
            };
            assert!(load(&csv, &TimeZone::UTC).is_err(), "{tail}");
        }
        assert!(load(&format!("{header},Date"), &TimeZone::UTC).is_err());
        assert_eq!(number("1,200"), Some(1200));
        assert_eq!(number("12,34"), None);
        assert_eq!(cost("$1,234.56"), Some(1234.56));
        assert_eq!(cost("Included"), None);
        assert_eq!(cost("$1.23,45"), None);
        assert_eq!(cost("$.25"), Some(0.25));
    }
}
