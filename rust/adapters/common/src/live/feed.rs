//! One foreground driver for sources with incremental or snapshot readers.
//! Only the selected reader runs, only while the user is running live/stream.
use super::{
    AlertState, AlertThresholds, Burn, Dashboard, DashboardView, LiveBook, LiveEvent, LiveMetrics,
    LiveOutput, MetricsServer, TotalsStream, detect_output, map_stream_result, render_prometheus,
    write_json_line, write_labeled_human_line,
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    thread,
    time::Duration,
};
use turbotokens_core::{Result, cli::LiveArgs, json_float};

pub struct Frame<'a> {
    pub book: &'a LiveBook,
    pub burn: &'a mut Burn,
    pub files: usize,
    pub time_labels: &'a [Option<&'static str>],
    pub stale: bool,
}

pub trait Feed {
    /// First call seeds history. Later calls emit just newly observed usage.
    fn read(&mut self, seed: bool, events: &mut Vec<LiveEvent>) -> Result<Frame<'_>>;
}

impl Frame<'_> {
    fn snapshot(&self, agent: &str) -> Value {
        let t = &self.book.today_totals;
        json!({
            "type":"snapshot", "agent":agent, "date":self.book.today, "files":self.files,
            "inputTokens":t.input_tokens, "outputTokens":t.output_tokens,
            "cacheCreationTokens":t.cache_creation_tokens, "cacheReadTokens":t.cache_read_tokens,
            "totalTokens":t.total(), "cost":json_float(t.cost)
        })
    }

    fn metrics(&mut self) -> LiveMetrics {
        let t = &self.book.today_totals;
        LiveMetrics {
            input_tokens: t.input_tokens,
            output_tokens: t.output_tokens,
            cache_creation_tokens: t.cache_creation_tokens,
            cache_read_tokens: t.cache_read_tokens,
            cost_usd: t.cost,
            tokens_per_minute: self.burn.rate(),
            model_tokens: self
                .book
                .model_totals
                .iter()
                .map(|(k, v)| (k.clone(), v.total()))
                .collect(),
            sessions_active: self.book.sessions_active(),
            files_watched: self.files as u64,
        }
    }

    fn dashboard<'a>(
        &'a mut self,
        label: &str,
        interval_ms: u64,
        banner: Option<&'a str>,
    ) -> DashboardView<'a> {
        DashboardView {
            dirs: label.to_owned(),
            interval_ms,
            files_watched: self.files,
            today: &self.book.today,
            today_totals: &self.book.today_totals,
            burn_rate: self.burn.rate(),
            burn_sparkline: self.burn.sparkline(12),
            models: self
                .book
                .model_totals
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            sessions: self.book.session_views(),
            recent: &self.book.recent,
            alert_banner: banner,
        }
    }
}

impl LiveBook {
    pub fn check_alerts(&self, alerts: &mut AlertState) -> Vec<super::Alert> {
        alerts.check(
            &self.today,
            self.today_totals.cost,
            self.today_totals.total(),
        )
    }
}

pub fn run_feed<F: Feed>(
    args: &LiveArgs,
    agent: &'static str,
    label: &str,
    mut source: F,
) -> Result<()> {
    let shared = &args.shared;
    let output = detect_output(shared.json);
    let metrics = args
        .serve
        .as_deref()
        .map(MetricsServer::start)
        .transpose()?;
    let mut events = Vec::new();
    let mut dashboard = Dashboard::default();
    let mut alerts = AlertState::new(AlertThresholds {
        cost: args.alert_cost,
        tokens: args.alert_tokens,
    });
    let mut banner = None;
    let mut totals = TotalsStream::new(agent, shared.no_cost);
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let interval = Duration::from_millis(args.interval_ms);
    let mut seed = true;
    loop {
        events.clear();
        let mut frame = source.read(seed, &mut events)?;
        if frame.stale {
            if let Some(server) = &metrics {
                server.update("# collector input unavailable\n".to_owned());
            }
            thread::sleep(interval);
            continue;
        }
        let result = (|| -> io::Result<()> {
            if args.totals {
                totals.write(&mut out, frame.book, frame.burn)?;
            } else {
                match output {
                    LiveOutput::Json => {
                        let mut emit = |mut value: Value| {
                            if shared.no_cost {
                                value.as_object_mut().unwrap().remove("cost");
                            }
                            write_json_line(&mut out, &value)
                        };
                        if seed {
                            emit(frame.snapshot(agent))?;
                        }
                        for (n, event) in events.iter().enumerate() {
                            let mut value = event.to_json();
                            if let Some(Some(label)) = frame.time_labels.get(n) {
                                value["timeSource"] = json!(label);
                                value["reportDate"] = json!(event.date);
                                if *label == "date" || *label == "fileDay" {
                                    value["timestamp"] = Value::Null;
                                }
                            }
                            emit(value)?;
                        }
                    }
                    LiveOutput::Human => {
                        for (n, event) in events.iter().enumerate() {
                            let label = frame.time_labels.get(n).copied().flatten();
                            write_labeled_human_line(&mut out, event, label, shared.no_cost)?;
                        }
                    }
                    LiveOutput::Dashboard
                        if seed || dashboard.should_render(!events.is_empty()) =>
                    {
                        dashboard.render(
                            shared,
                            &frame.dashboard(label, args.interval_ms, banner.as_deref()),
                            &mut out,
                        )?;
                    }
                    LiveOutput::Dashboard => {}
                }
            }
            for alert in frame.book.check_alerts(&mut alerts) {
                if let Some(url) = args.webhook.as_deref() {
                    post_webhook(url, &alert.to_json());
                }
                match output {
                    LiveOutput::Json => eprintln!("{}", alert.to_json()),
                    LiveOutput::Human => writeln!(out, "{}", alert.banner())?,
                    LiveOutput::Dashboard => banner = Some(alert.banner()),
                }
            }
            out.flush()
        })();
        if !map_stream_result(result)? {
            return Ok(());
        }
        if let Some(server) = &metrics {
            server.update(render_prometheus(&frame.metrics()));
        }
        seed = false;
        thread::sleep(interval);
    }
}

fn post_webhook(url: &str, body: &Value) {
    let result = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .new_agent()
        .post(url)
        .header("Content-Type", "application/json")
        .send(body.to_string());
    if result.is_err() {
        eprintln!("turbotokens live: webhook POST failed");
    }
}
