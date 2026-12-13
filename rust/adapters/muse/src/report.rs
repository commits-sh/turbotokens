pub use turbotokens_adapter_common::period::report_from_rows;

pub fn summarize_entries(
    entries: &[crate::LoadedEntry],
    kind: crate::cli::AgentReportKind,
) -> crate::Result<Vec<crate::UsageSummary>> {
    turbotokens_adapter_common::period::summarize_with_week_start(
        entries,
        kind,
        crate::cli::WeekDay::Sunday,
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::{
        LoadedEntry, PricingMap,
        cli::{AgentReportKind, SharedArgs},
        load_entries,
    };
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture, muse};

    fn fixture_entries() -> Vec<LoadedEntry> {
        let fixture = fs_fixture!({});
        muse::write_fixture(fixture.root());
        let _env = EnvVarsGuard::set_many([
            (
                "MUSE_DATA_DIR",
                Some(fixture.root().as_os_str().to_os_string()),
            ),
            ("XDG_DATA_HOME", None::<OsString>),
        ]);
        let shared = SharedArgs {
            timezone: Some("UTC".to_string()),
            offline: true,
            single_thread: true,
            ..SharedArgs::default()
        };
        load_entries(&shared, &PricingMap::load_embedded()).unwrap()
    }

    #[test]
    fn reports_daily_and_session_totals() {
        let entries = fixture_entries();

        let daily = summarize_entries(&entries, AgentReportKind::Daily).unwrap();
        let report = report_from_rows(&daily, AgentReportKind::Daily);
        assert_eq!(report["daily"][0]["date"], "2099-01-02");
        assert_eq!(report["daily"][0]["totalTokens"], 110 + 330);
        assert_eq!(report["daily"][1]["date"], "2099-01-15");
        assert_eq!(report["daily"][1]["totalTokens"], 220 + 88 + 55);
        assert_eq!(report["daily"][2]["totalTokens"], 1_100 + 550);
        assert_eq!(report["totals"]["totalTokens"], muse::FIXTURE_TOTAL_TOKENS);
        assert!(report["totals"]["totalCost"].as_f64().unwrap() > 0.0);

        let sessions = summarize_entries(&entries, AgentReportKind::Session).unwrap();
        let report = report_from_rows(&sessions, AgentReportKind::Session);
        assert_eq!(report["sessions"][0]["sessionId"], "child-a");
        assert_eq!(report["sessions"][1]["sessionId"], "child-r");
        assert_eq!(report["sessions"][1]["totalTokens"], 88);
        assert_eq!(report["sessions"][2]["sessionId"], "session-a");
        assert_eq!(report["sessions"][2]["projectPath"], "/workspace/project-a");
        assert_eq!(report["sessions"][2]["totalTokens"], 110 + 220 + 330);
        assert_eq!(report["sessions"][3]["sessionId"], "session-b");
        assert_eq!(report["sessions"][3]["totalTokens"], 1_100 + 550);
        assert_eq!(report["totals"]["totalTokens"], muse::FIXTURE_TOTAL_TOKENS);
    }

    #[test]
    fn snapshots_focused_muse_json_reports_for_daily_monthly_weekly_and_session() {
        let entries = fixture_entries();
        let daily = summarize_entries(&entries, AgentReportKind::Daily).unwrap();
        let monthly = summarize_entries(&entries, AgentReportKind::Monthly).unwrap();
        let weekly = summarize_entries(&entries, AgentReportKind::Weekly).unwrap();
        let session = summarize_entries(&entries, AgentReportKind::Session).unwrap();

        insta::assert_json_snapshot!(
            "focused_muse_daily_json",
            report_from_rows(&daily, AgentReportKind::Daily)
        );
        insta::assert_json_snapshot!(
            "focused_muse_monthly_json",
            report_from_rows(&monthly, AgentReportKind::Monthly)
        );
        insta::assert_json_snapshot!(
            "focused_muse_weekly_json",
            report_from_rows(&weekly, AgentReportKind::Weekly)
        );
        insta::assert_json_snapshot!(
            "focused_muse_session_json",
            report_from_rows(&session, AgentReportKind::Session)
        );
    }
}
