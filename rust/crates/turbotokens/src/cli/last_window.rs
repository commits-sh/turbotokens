use turbotokens_cli::{AgentCommandArgs, AgentReportKind, Command, SharedArgs, WeekDay};
use turbotokens_core::{PeriodUnit, TimestampMs, format_date, last_periods_since, utc_now};

use super::Cli;

/// Turns `--last N` into inclusive `--since` and `--until` dates. A skewed
/// device clock can otherwise extend a window past the local calendar day.
///
/// The count means "the most recent N periods of the report's own unit", so it
/// can only be resolved once the command is known: `daily --last 1` is today,
/// `weekly --last 1` is the current week, `monthly --last 1` is this month.
pub(crate) fn resolve(cli: &mut Cli) -> Result<(), String> {
    resolve_at(cli, utc_now())
}

fn resolve_at(cli: &mut Cli, now: TimestampMs) -> Result<(), String> {
    let Some((shared, unit, start_of_week)) = window_target(cli) else {
        return Ok(());
    };
    let Some(last) = shared.last else {
        return Ok(());
    };
    let today = format_date(now, shared.timezone.as_deref());
    let Some(since) = last_periods_since(unit, last, &today, start_of_week) else {
        return Err(format!(
            "--last {last} exceeds the supported date range. Use --since for a start date."
        ));
    };
    shared.since = Some(since);
    shared.until = Some(today.replace('-', ""));
    Ok(())
}

fn window_target(cli: &mut Cli) -> Option<(&mut SharedArgs, PeriodUnit, WeekDay)> {
    match cli.command.as_mut() {
        // A bare `turbotokens` is the unified daily report.
        None => Some((&mut cli.shared, PeriodUnit::Day, UNIFIED_WEEK_START)),
        Some(Command::Daily(args)) => Some((&mut args.shared, PeriodUnit::Day, UNIFIED_WEEK_START)),
        Some(Command::Models(args)) => {
            Some((&mut args.shared, PeriodUnit::Day, UNIFIED_WEEK_START))
        }
        Some(Command::Dashboard(args)) => {
            Some((&mut args.shared, PeriodUnit::Day, UNIFIED_WEEK_START))
        }
        Some(Command::Monthly(shared)) => Some((shared, PeriodUnit::Month, UNIFIED_WEEK_START)),
        Some(Command::Weekly(args)) => {
            let start_of_week = args.start_of_week;
            Some((&mut args.shared, PeriodUnit::Week, start_of_week))
        }
        // Preserve the existing Sunday grouping on these two direct reports.
        Some(Command::Muse(args) | Command::ZCode(args)) => {
            agent_window_target(args, WeekDay::Sunday)
        }
        Some(
            Command::All(args)
            | Command::Codex(args)
            | Command::OpenCode(args)
            | Command::Amp(args)
            | Command::Droid(args)
            | Command::Codebuff(args)
            | Command::Hermes(args)
            | Command::Pi(args)
            | Command::Goose(args)
            | Command::Grok(args)
            | Command::Kilo(args)
            | Command::Copilot(args)
            | Command::Gemini(args)
            | Command::Antigravity(args)
            | Command::Kimi(args)
            | Command::Qwen(args)
            | Command::OpenClaw(args)
            | Command::GrokBot(args)
            | Command::T3Code(args)
            | Command::OpenRouter(args),
        ) => agent_window_target(args, UNIFIED_WEEK_START),
        Some(
            Command::Session(_)
            | Command::Blocks(_)
            | Command::Statusline(_)
            | Command::Live(_)
            | Command::Daemon(_)
            | Command::Doctor(_)
            | Command::Limits(_)
            | Command::Import(_)
            | Command::Cloud { .. }
            | Command::ChatImport(_)
            | Command::Heatmap(_)
            | Command::Wrapped(_)
            | Command::Completions(_),
        ) => None,
    }
}

/// Keep each --last window on the same boundary as its report buckets.
const UNIFIED_WEEK_START: WeekDay = WeekDay::Monday;

fn agent_window_target(
    args: &mut AgentCommandArgs,
    start_of_week: WeekDay,
) -> Option<(&mut SharedArgs, PeriodUnit, WeekDay)> {
    let unit = match args.kind {
        AgentReportKind::Daily => PeriodUnit::Day,
        AgentReportKind::Weekly => PeriodUnit::Week,
        AgentReportKind::Monthly => PeriodUnit::Month,
        AgentReportKind::Session => return None,
    };
    Some((&mut args.shared, unit, start_of_week))
}

#[cfg(test)]
mod tests {
    use turbotokens_cli::{
        CodexSpeed, DashboardArgs, ModelSort, ModelsArgs, SortOrder, WeeklyArgs,
    };
    use turbotokens_core::{date_within_range, parse_ts_timestamp};

    use super::*;

    fn shared_with_last(last: u32) -> SharedArgs {
        SharedArgs {
            last: Some(last),
            timezone: Some("UTC".to_string()),
            ..SharedArgs::with_defaults()
        }
    }

    fn agent_command(kind: AgentReportKind, last: u32) -> AgentCommandArgs {
        AgentCommandArgs {
            shared: shared_with_last(last),
            kind,
            sections: None,
            by_agent: false,
            pi_path: None,
            open_claw_path: None,
            codex_speed: CodexSpeed::Auto,
        }
    }

    fn resolved_since(command: Command) -> Option<String> {
        let mut cli = Cli {
            command: Some(command),
            shared: SharedArgs::with_defaults(),
        };
        resolve(&mut cli).unwrap();
        match cli.command {
            Some(Command::All(args)) | Some(Command::Codex(args)) | Some(Command::Gemini(args)) => {
                args.shared.since
            }
            Some(Command::Weekly(args)) => args.shared.since,
            Some(Command::Monthly(shared)) => shared.since,
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn models_count_calendar_days_in_the_report_timezone() {
        let mut cli = Cli {
            command: Some(Command::Models(ModelsArgs {
                shared: SharedArgs {
                    timezone: Some("America/Los_Angeles".into()),
                    ..shared_with_last(2)
                },
                filter: None,
                sort: ModelSort::Tokens,
            })),
            shared: SharedArgs::with_defaults(),
        };
        resolve_at(
            &mut cli,
            parse_ts_timestamp("2024-03-01T00:00:02Z").unwrap(),
        )
        .unwrap();
        let (shared, _, _) = window_target(&mut cli).unwrap();
        assert_eq!(shared.since.as_deref(), Some("20240228"));
        assert_eq!(shared.until.as_deref(), Some("20240229"));
    }

    #[test]
    fn dashboard_excludes_tomorrow_in_the_report_timezone() {
        let now = parse_ts_timestamp("2024-03-01T00:00:02Z").unwrap();
        for (zone, first, last, next) in [
            ("UTC", "20240201", "20240301", "2024-03-02"),
            ("America/Los_Angeles", "20240131", "20240229", "2024-03-01"),
        ] {
            let mut cli = Cli {
                command: Some(Command::Dashboard(DashboardArgs {
                    shared: SharedArgs {
                        timezone: Some(zone.into()),
                        ..shared_with_last(30)
                    },
                    out: "report.html".into(),
                    demo: false,
                })),
                shared: SharedArgs::with_defaults(),
            };
            resolve_at(&mut cli, now).unwrap();
            let (args, _, _) = window_target(&mut cli).unwrap();
            let (start, end) = (args.since.as_deref(), args.until.as_deref());
            assert_eq!((start, end), (Some(first), Some(last)));
            assert!(!date_within_range(next, start, end));
        }
    }

    #[test]
    fn resolves_the_unified_daily_window_to_today() {
        let today = format_date(utc_now(), Some("UTC")).replace('-', "");

        let since = resolved_since(Command::All(agent_command(AgentReportKind::Daily, 1)));

        assert_eq!(since.as_deref(), Some(today.as_str()));
    }

    #[test]
    fn resolves_agent_report_kinds_to_their_own_period() {
        let weekly = resolved_since(Command::Codex(agent_command(AgentReportKind::Weekly, 1)));
        let gemini_weekly =
            resolved_since(Command::Gemini(agent_command(AgentReportKind::Weekly, 1)));
        let monthly = resolved_since(Command::Codex(agent_command(AgentReportKind::Monthly, 1)));

        let today = format_date(utc_now(), Some("UTC"));
        assert_eq!(
            weekly,
            last_periods_since(PeriodUnit::Week, 1, &today, WeekDay::Monday)
        );
        assert_eq!(
            gemini_weekly,
            last_periods_since(PeriodUnit::Week, 1, &today, WeekDay::Monday)
        );
        assert_eq!(
            monthly,
            last_periods_since(PeriodUnit::Month, 1, &today, WeekDay::Monday)
        );
    }

    #[test]
    fn weekly_last_uses_each_report_boundary_over_the_weekend() {
        for (date, monday, sunday) in [
            ("2026-12-12", "20261207", "20261206"),
            ("2026-12-13", "20261207", "20261213"),
            ("2026-12-14", "20261214", "20261213"),
        ] {
            let now = parse_ts_timestamp(&format!("{date}T12:00:00Z")).unwrap();
            let week = || agent_command(AgentReportKind::Weekly, 1);
            for (command, expected) in [
                (Command::OpenRouter(week()), monday),
                (Command::GrokBot(week()), monday),
                (Command::T3Code(week()), monday),
                (Command::Hermes(week()), monday),
                (Command::Muse(week()), sunday),
                (Command::ZCode(week()), sunday),
            ] {
                let mut cli = Cli {
                    command: Some(command),
                    shared: SharedArgs::with_defaults(),
                };
                resolve_at(&mut cli, now).unwrap();
                let (shared, _, _) = window_target(&mut cli).unwrap();
                assert_eq!(shared.since.as_deref(), Some(expected));
                assert_eq!(
                    shared.until.as_deref(),
                    Some(date.replace('-', "").as_str())
                );
            }
        }
    }

    #[test]
    fn keeps_the_claude_weekly_start_of_week() {
        let since = resolved_since(Command::Weekly(WeeklyArgs {
            shared: shared_with_last(1),
            start_of_week: WeekDay::Sunday,
        }));

        let today = format_date(utc_now(), Some("UTC"));
        assert_eq!(
            since,
            last_periods_since(PeriodUnit::Week, 1, &today, WeekDay::Sunday)
        );
    }

    #[test]
    fn leaves_commands_without_last_untouched() {
        let mut cli = Cli {
            command: Some(Command::Monthly(SharedArgs {
                order: SortOrder::Desc,
                ..SharedArgs::with_defaults()
            })),
            shared: SharedArgs::with_defaults(),
        };

        resolve(&mut cli).unwrap();

        let Some(Command::Monthly(shared)) = cli.command else {
            panic!("expected monthly command");
        };
        assert!(shared.since.is_none());
        assert!(shared.until.is_none());
    }

    #[test]
    fn resolves_the_bare_command_as_a_daily_window() {
        let mut cli = Cli {
            command: None,
            shared: shared_with_last(2),
        };

        resolve(&mut cli).unwrap();

        let today = format_date(utc_now(), Some("UTC"));
        assert_eq!(
            cli.shared.since,
            last_periods_since(PeriodUnit::Day, 2, &today, WeekDay::Monday)
        );
    }
}
