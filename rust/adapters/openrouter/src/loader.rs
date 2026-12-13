use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use turbotokens_core::{LoadedEntry, PricingMap, Result, cli::SharedArgs, cli_error, parse_tz};

use crate::{
    parser::{Details, Receipt},
    paths::receipt_files,
};

pub(crate) fn read_file(path: &Path) -> Result<Vec<Receipt>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    let mut records = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        number += 1;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(row) = Receipt::parse(&line) {
            records.push(row);
        } else if !line.ends_with(b"\n")
            && serde_json::from_slice::<serde_json::Value>(&line).is_err_and(|e| e.is_eof())
        {
            // An append still in progress will be read on the next change.
            break;
        } else {
            return Err(cli_error(format!(
                "Invalid OpenRouter receipt on line {number} of {}.",
                path.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
    }
    Ok(records)
}

pub(crate) fn load(shared: &SharedArgs) -> Result<(Vec<LoadedEntry>, HashMap<String, Details>)> {
    let files = receipt_files()?.into_iter().map(|p| read_file(&p));
    combine(shared, files)
}

pub(crate) fn combine(
    shared: &SharedArgs,
    files: impl IntoIterator<Item = Result<Vec<Receipt>>>,
) -> Result<(Vec<LoadedEntry>, HashMap<String, Details>)> {
    let mut rows = BTreeMap::new();
    for file in files {
        for receipt in file? {
            if let Some(existing) = rows.get(&receipt.generation) {
                if *existing != receipt {
                    return Err(cli_error(
                        "Conflicting OpenRouter receipts for the same generation. No totals produced.",
                    ));
                }
                continue;
            }
            rows.insert(receipt.generation.clone(), receipt);
        }
    }
    let tz = parse_tz(shared.timezone.as_deref());
    let mut entries = Vec::with_capacity(rows.len());
    let mut details = HashMap::with_capacity(rows.len());
    for (key, receipt) in rows {
        let (entry, detail) = receipt.into_entry(tz.as_ref());
        entries.push(entry);
        details.insert(key, detail);
    }
    entries.sort_by_key(|e| e.timestamp);
    Ok((entries, details))
}

pub fn load_entries(shared: &SharedArgs, _: &PricingMap) -> Result<Vec<LoadedEntry>> {
    load(shared).map(|(entries, _)| entries)
}
