//! Write a single offline report. The same file can open exported daily JSON.
use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
};

use crate::{Context as _, Result, cli::DashboardArgs};

const TEMPLATE: &str = include_str!("../../../../../examples/dashboard.html");
const EMPTY_DATA: &str = r#"<script type="application/json" id="report-data">null</script>"#;
const SAMPLE: &str = r#"<script type="application/json" id="sample-data">"#;

pub(crate) fn run(args: &DashboardArgs) -> Result<()> {
    super::validate_report_window(&args.shared)?;
    let html = if args.demo {
        TEMPLATE.to_owned()
    } else {
        let report = turbotokens_adapter_all::load_dashboard_report(&args.shared)?;
        embed(&report)
    };
    if args.out == Path::new("-") {
        return io::stdout()
            .lock()
            .write_all(html.as_bytes())
            .context("Failed to write dashboard to stdout");
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let path = args.out.display();
    let mut file = options.open(&args.out).context(format!(
        "Cannot create {path}. Choose an unused path with --out"
    ))?;
    file.write_all(html.as_bytes())
        .context(format!("Failed to write dashboard to {path}"))?;
    eprintln!("Open {path} in your browser. The report works offline.");
    Ok(())
}

fn embed(report: &serde_json::Value) -> String {
    // JSON string quoting alone cannot stop the HTML parser from closing
    // the data script when a model ID contains a literal </script> tag.
    let data = report
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    // Omit all sample numbers, including sample prices, from real exports.
    let (head, sample) = TEMPLATE
        .split_once(SAMPLE)
        .expect("dashboard sample marker");
    let (_, tail) = sample
        .split_once("</script>")
        .expect("dashboard sample end");
    let mut html = head.replacen(EMPTY_DATA, &EMPTY_DATA.replacen("null", &data, 1), 1);
    html.push_str(tail);
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_is_inert_and_round_trips_even_with_markup_in_a_model_name() {
        assert_eq!(TEMPLATE.matches(EMPTY_DATA).count(), 1);
        assert_eq!(TEMPLATE.matches(SAMPLE).count(), 1);
        let report = serde_json::json!({"modelName": "</ScRiPt><img src=x onerror=alert(1)>&\""});
        let html = embed(&report);
        assert!(!html.contains("<img src=x"));
        assert!(!html.contains(SAMPLE));
        let data = html.split_once(r#"id="report-data">"#).unwrap().1;
        let data = data.split_once("</script>").unwrap().0;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(data).unwrap(),
            report
        );
    }
}
