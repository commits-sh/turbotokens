use std::{env, fs, path::PathBuf};

use turbotokens_core::{Result, home::home_dir};

fn configured(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

pub fn receipts_dir() -> Option<PathBuf> {
    if let Some(folder) = configured("OPENROUTER_USAGE_DIR") {
        return Some(folder);
    }
    let harness = configured("COMMITS_HARNESS_DIR").or_else(|| {
        let state =
            configured("XDG_STATE_HOME").or_else(|| home_dir().map(|h| h.join(".local/state")))?;
        Some(state.join("commits.sh/harness"))
    })?;
    Some(harness.join("usage/openrouter"))
}

pub fn receipt_files() -> Result<Vec<PathBuf>> {
    discover(false)
}

fn discover(first_only: bool) -> Result<Vec<PathBuf>> {
    let Some(dir) = receipts_dir() else {
        return Ok(vec![]);
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(err) => return Err(err.into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if stem.len() == 10
            && stem.parse::<jiff::civil::Date>().is_ok()
            && entry.file_type()?.is_file()
        {
            files.push(entry.path());
            if first_only {
                break;
            }
        }
    }
    files.sort();
    Ok(files)
}

pub fn has_data() -> bool {
    discover(true).is_ok_and(|files| !files.is_empty())
}
