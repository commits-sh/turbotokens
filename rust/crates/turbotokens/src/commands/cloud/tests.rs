use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    thread,
};

use turbotokens_test_support::Fixture;

use super::*;

const PROFILE: &str = "/api/oauth/profile";
const LIST: &str = "/v1/code/sessions?limit=100";
const CHATS: &str = "/conversations?offset=0&limit=28&order=updated";
const ARCHIVE: &str = "/conversations?offset=0&limit=28&order=updated&is_archived=true";

// No configurable host in the CLI. Feed only made-up credentials to loopback.
fn scan(path: &Path, source: Source, script: Vec<(&'static str, u16, String)>) -> Result<Ledger> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for (path, status, body) in script {
            let (mut socket, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&socket).lines().map(|s| s.unwrap());
            assert_eq!(lines.next().unwrap(), format!("GET {path} HTTP/1.1"));
            let headers = lines
                .take_while(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
                .to_lowercase();
            assert!(headers.contains("authorization: bearer fake-token"));
            if source == Source::ChatGPT {
                assert!(headers.contains("chatgpt-account-id: fake-account"));
            } else if path != PROFILE {
                assert!(headers.contains("x-organization-uuid: fake-org"));
                assert!(headers.contains("anthropic-beta: ccr-byoc-2025-07-29"));
            }
            write!(
                socket,
                "HTTP/1.1 {status} Status\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let mut state = State::open(path.to_owned())?;
    let mut client = Client::new(source, &origin, "fake-token".into());
    match source {
        Source::Claude => client.sessions(&mut state)?,
        Source::ChatGPT => {
            client.account = "fake-account".into();
            client.chats(&mut state)?;
        }
    }
    server.join().unwrap();
    Ok(state.ledger)
}

fn profile() -> (&'static str, u16, String) {
    (
        PROFILE,
        200,
        json!({"organization":{"uuid":"fake-org"}}).to_string(),
    )
}

fn total(ledger: &Ledger) -> u64 {
    ledger
        .sessions
        .values()
        .flat_map(|s| &s.rows)
        .map(|r| r.usage.counts.total())
        .sum()
}

#[test]
fn overlapping_legacy_pages_do_not_invent_process_restarts() {
    for (first, second, expected) in [
        (vec![40, 30, 20], vec![30, 20, 10], 40),
        (vec![30, 20], vec![30, 20, 10], 30),
        (vec![20, 10, 20, 10], vec![10], 40),
    ] {
        let fixture = Fixture::new();
        let page = |counts: Vec<u64>, next: Option<&str>| {
            let events = counts
                .into_iter()
                .map(|n| {
                    json!({
                        "created_at": 1700000000,
                        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":n}}}
                    })
                })
                .collect::<Vec<_>>();
            json!({"data":events,"next_cursor":next}).to_string()
        };
        let ledger = scan(
            &fixture.path("state/cloud.json"),
            Source::Claude,
            vec![
                profile(),
                (LIST, 200, json!({"data":[{"id":"one"}]}).to_string()),
                (
                    "/v1/code/sessions/one/events?limit=500",
                    200,
                    page(first, Some("next")),
                ),
                (
                    "/v1/code/sessions/one/events?limit=500&cursor=next",
                    200,
                    page(second, None),
                ),
            ],
        )
        .unwrap();
        assert_eq!(total(&ledger), expected);
    }
}

#[test]
fn rotating_cursors_cannot_keep_stalled_session_or_event_pages_alive() {
    let bridge = json!({"id":"local","environment_kind":"bridge"});
    let event = json!({"sequence_num":5,"payload":{"type":"system"}});
    for (base, row) in [
        (LIST, bridge),
        ("/v1/code/sessions/one/events?limit=500", event),
    ] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let mut script = vec![profile()];
        if base != LIST {
            script.push((
                LIST,
                200,
                json!({"data":[{"id":"one"},{"id":"two"}]}).to_string(),
            ));
        }
        for (index, path) in (if base == LIST {
            [
                LIST,
                "/v1/code/sessions?limit=100&cursor=a",
                "/v1/code/sessions?limit=100&cursor=b",
                "/v1/code/sessions?limit=100&cursor=c",
            ]
        } else {
            [
                base,
                "/v1/code/sessions/one/events?limit=500&cursor=a",
                "/v1/code/sessions/one/events?limit=500&cursor=b",
                "/v1/code/sessions/one/events?limit=500&cursor=c",
            ]
        })
        .into_iter()
        .enumerate()
        {
            let cursor = ["a", "b", "c", "d"][index];
            script.push((
                path,
                200,
                json!({"data":[row],"next_cursor":cursor}).to_string(),
            ));
        }
        if base != LIST {
            script.push(("/v1/code/sessions/two/events?limit=500", 200,
                json!({"data":[{"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":17}}}}]}).to_string()));
        }
        let error = scan(&file, Source::Claude, script).err().unwrap();
        assert!(error.to_string().contains("pagination data"), "{error}");
        if base != LIST {
            let ledger = State::open(file).unwrap().ledger;
            assert_eq!(total(&ledger), 17);
            assert_eq!(ledger.sessions.len(), 1);
        }
    }
}

#[test]
fn missing_or_malformed_event_pages_leave_other_sessions_readable() {
    for (status, page) in [
        (200, json!({"data":[],"has_more":true})),
        (200, json!({"data":[],"next_cursor":42})),
        (404, json!({})),
        (410, json!({})),
    ] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let script = vec![
            profile(),
            (LIST, 200, json!({"data":[{"id":"one"},{"id":"two"}]}).to_string()),
            ("/v1/code/sessions/one/events?limit=500",status,page.to_string()),
            ("/v1/code/sessions/two/events?limit=500",200,
                json!({"data":[{"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":17}}}}]}).to_string()),
        ];
        assert!(scan(&file, Source::Claude, script).is_err());
        let ledger = State::open(file).unwrap().ledger;
        assert_eq!(total(&ledger), 17);
        assert_eq!(ledger.sessions.len(), 1);
    }
}

#[test]
fn mixed_history_ignores_anchored_replays_inside_older_pages() {
    for anchor in [20, 30, 40] {
        let mut history = claude::History::default();
        let page = |values: &[i32]| {
            values.iter().map(|&n| {
            let mut event = json!({"created_at":1700000000,"type":"result","modelUsage":{"main":{"inputTokens":n}}});
            if n == anchor {
                event["event_id"] = json!("identified");
            }
            serde_json::from_value(event).unwrap()
        }).collect()
        };
        assert!(history.append_page(page(&[40, 30, 20])));
        assert!(history.append_page(page(&[30, 20, 10])));
        assert!(!history.append_page(page(&[40, 30, 20])));
        if anchor != 40 {
            assert!(!history.append_page(page(&[30, 20])));
        }
        assert!(history.append_page(page(&[20, 10, 5])));
        assert_eq!(history.events.len(), 5);
    }
}

#[test]
fn metadata_only_pages_and_tied_legacy_records_prove_progress() {
    let mut history = claude::History::default();
    for n in (1..=12).rev() {
        for data in [
            json!({"type":"system","sequence_num":n}),
            json!({"type":"system","event_id":format!("evt-{n}")}),
            json!({"type":"system","timestamp":1700000000+n}),
            json!({"type":"result","created_at":1700000000,"modelUsage":{"main":{"inputTokens":n}}}),
        ] {
            let page = || vec![serde_json::from_value(data.clone()).unwrap()];
            assert!(history.append_page(page()));
            assert!(!history.append_page(page()));
            assert!(!history.append_page(page()));
        }
    }
    assert!(!history.behind(Some(12)));
    assert!(history.behind(Some(13)));
    assert_eq!(history.events.len(), 12);
}

#[test]
fn reverse_pages_restarts_helpers_uncovered_runs_and_repeated_fragments() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let list = (
        LIST,
        200,
        json!({"data":[{"id":"skip","environment_kind":"bridge"},
        {"id":"private-code","last_event_sequence_num":7}],"next_cursor":"p+2="})
        .to_string(),
    );
    let page2 = (
        "/v1/code/sessions?limit=100&cursor=p%2B2%3D",
        200,
        json!({"data":[{"id":"unfinished","updated_at":"stamp"}]}).to_string(),
    );
    let event = |ts: &str, payload: Value| json!({"created_at":ts, "payload":payload});
    let early = "2025-05-31T16:59:59-07:00";
    let late = "2025-06-01T09:00:01+09:00";
    let result = |i, o, h| json!({"type":"result","modelUsage":{"main[1m]":{"inputTokens":i,"outputTokens":o,"cacheReadInputTokens":6,"cacheCreationInputTokens":4},"helper":{"inputTokens":h}}});
    let reply = |id, o| json!({"type":"assistant","message":{"id":id,"model":"main","usage":{"input_tokens":3,"output_tokens":o}}});
    let head = json!({"data":[event(late, result(14,1,7)),event(late, result(12,3,5)),event(late,reply("covered",2))],"next_cursor":"more"});
    let tail = json!({"data":[event(early,result(10,2,4)),event(early,reply("covered",1)),
        {"payload":{"type":"system","subtype":"init"}},event(early,reply("before",1))]});
    let unfinished =
        json!({"data":[event(late,reply("private-msg",5)),event(early,reply("private-msg",1))]});
    let ledger = scan(
        &file,
        Source::Claude,
        vec![
            profile(),
            list.clone(),
            page2.clone(),
            (
                "/v1/code/sessions/private-code/events?limit=500",
                200,
                head.to_string(),
            ),
            (
                "/v1/code/sessions/private-code/events?limit=500&cursor=more",
                200,
                tail.to_string(),
            ),
            (
                "/v1/code/sessions/unfinished/events?limit=500",
                200,
                unfinished.to_string(),
            ),
        ],
    )
    .unwrap();
    // A turn init does not reset cumulative counters. Only the unfinished session has a tail.
    assert_eq!(total(&ledger), 30 + 32 + 8);
    let rows: Vec<_> = ledger.sessions.values().flat_map(|s| &s.rows).collect();
    assert!(
        rows.iter()
            .any(|r| r.day == "2025-06-01" && r.model == "helper" && r.usage.counts.input == 8)
    );
    assert!(
        rows.iter()
            .any(|r| r.day == "2025-05-31" && r.usage.counts.output == 5)
    );
    let again = scan(&file, Source::Claude, vec![profile(), list, page2]).unwrap();
    assert_eq!(total(&ledger), total(&again));
    let data = fs::read_to_string(&file).unwrap();
    for secret in [
        "fake-",
        "private-",
        "before",
        "stamp",
        "covered",
        "09:00",
        "unfinished",
    ] {
        assert!(!data.contains(secret));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    state::forget(&file).unwrap();
    state::forget(&file).unwrap();
    assert!(!file.exists());
}

#[test]
fn interruption_reopens_checkpoint_and_only_replaces_changed_chats() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let first = (
        CHATS,
        200,
        json!({"total":2,"items":[{"id":"private-chat","update_time":1}]}).to_string(),
    );
    let second = (
        "/conversations?offset=1&limit=28&order=updated",
        200,
        json!({"total":2,"items":[{"id":"other","update_time":2}]}).to_string(),
    );
    let archive = (ARCHIVE, 200, json!({"items":[]}).to_string());
    let detail = json!({"title":"private-title","create_time":1700000000,"default_model_slug":"gpt-5","mapping":{
        "a":{"message":{"author":{"role":"user"},"content":{"parts":["abcdefgh"]}}},
        "b":{"parent":"a","message":{"author":{"role":"assistant"},"content":{"content_type":"thoughts","thoughts":[{"summary":"abcd"}]}}},
        "c":{"parent":"b","message":{"author":{"role":"assistant"},"content":{"content_type":"code","text":"abcd"}}},
        "d":{"parent":"c","message":{"author":{"role":"tool"},"content":{"content_type":"execution_output","text":"abcdefgh"}}},
        "e":{"parent":"d","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["ok"]}}},
        "f":{"parent":"a","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["ok"]}}}
    }}).to_string();
    // Drop the listener while the second detail is outstanding.
    assert!(
        scan(
            &file,
            Source::ChatGPT,
            vec![
                first.clone(),
                ("/conversation/private-chat", 200, detail.clone()),
                second.clone()
            ]
        )
        .is_err()
    );
    let saved = fs::read_to_string(&file).unwrap();
    assert!(!saved.contains("private") && !saved.contains("abcdefgh"));
    let ledger = scan(
        &file,
        Source::ChatGPT,
        vec![
            first.clone(),
            second.clone(),
            ("/conversation/other", 200, detail),
            archive.clone(),
        ],
    )
    .unwrap();
    for s in ledger.sessions.values() {
        assert_eq!(
            s.rows[0].usage.counts,
            Counts {
                input: 8,
                output: 4,
                cache_read: 2,
                cache_write: 0
            }
        );
    }
    assert_eq!(total(&ledger), 28);
    let update = (
        CHATS,
        200,
        first.2.replace("\"update_time\":1", "\"update_time\":3"),
    );
    let bad = scan(
        &file,
        Source::ChatGPT,
        vec![
            update.clone(),
            ("/conversation/private-chat", 200, "{broken".into()),
        ],
    );
    assert!(bad.is_err());
    assert_eq!(
        total(
            &turbotokens_adapter_all::cloud::read(&file)
                .unwrap()
                .unwrap()
        ),
        28
    );
    let revised = scan(
        &file,
        Source::ChatGPT,
        vec![
            update,
            (
                "/conversation/private-chat",
                200,
                json!({"create_time":1700000000,"mapping":{
                    "a":{"message":{"author":{"role":"user"},"content":{"parts":["abcd"]}}},
                    "b":{"parent":"a","message":{"author":{"role":"assistant"},
                        "content":{"content_type":"text","parts":["ok"]}}}
                }})
                .to_string(),
            ),
            second,
            archive,
        ],
    )
    .unwrap();
    // A shorter, complete tree replaces the old chat. The other is unchanged.
    assert_eq!(total(&revised), 16);
}

const NEXT_CHATS: &str = "/conversations?offset=1&limit=28&order=updated";
const NEXT_ARCHIVE: &str = "/conversations?offset=1&limit=28&order=updated&is_archived=true";

fn chat_page(path: &'static str, page: Value) -> (&'static str, u16, String) {
    (path, 200, page.to_string())
}

fn chat_reply(path: &'static str) -> (&'static str, u16, String) {
    chat_reply_with_text(path, "ok")
}

fn chat_reply_with_text(path: &'static str, text: &str) -> (&'static str, u16, String) {
    let tree = json!({"create_time":1700000000,"mapping":{
        "q":{"message":{"author":{"role":"user"},"content":{"parts":["abcd"]}}},
        "r":{"parent":"q","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":[text]}}}
    }});
    (path, 200, tree.to_string())
}

#[test]
fn chat_lists_follow_short_pages_and_count_a_moving_chat_only_once() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let ledger = scan(
        &file,
        Source::ChatGPT,
        vec![
            chat_page(CHATS, json!({"items":[{"id":"a"}],"has_more":true})),
            chat_reply("/conversation/a"),
            chat_page(NEXT_CHATS, json!({"items":[{"id":"b"}],"has_more":false})),
            chat_reply("/conversation/b"),
            // The first archived conversation also appeared on the active list.
            chat_page(
                ARCHIVE,
                json!({"items":[{"id":"b"}],"has_more":true,"total":1}),
            ),
            chat_page(NEXT_ARCHIVE, json!({"items":[{"id":"c"}],"total":2})),
            chat_reply("/conversation/c"),
        ],
    )
    .unwrap();
    assert_eq!(ledger.sessions.len(), 3);
    assert_eq!(total(&ledger), 6);
}

#[test]
fn chat_lists_reject_empty_or_replayed_tails_and_resume_from_saved_details() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let first = chat_page(
        CHATS,
        json!({"items":[{"id":"a","update_time":1}],"total":2}),
    );
    let archive = chat_page(ARCHIVE, json!({"items":[]}));
    for tail in [json!({"items":[]}), json!({"items":[{"id":"a"}],"total":2})] {
        let mut script = vec![first.clone()];
        if !file.exists() {
            script.push(chat_reply("/conversation/a"));
        }
        script.extend([chat_page(NEXT_CHATS, tail), archive.clone()]);
        let error = scan(&file, Source::ChatGPT, script).err().unwrap();
        assert!(error.to_string().contains("invalid"));
        let saved = turbotokens_adapter_all::cloud::read(&file)
            .unwrap()
            .unwrap();
        assert_eq!(total(&saved), 2);
    }
    let ledger = scan(
        &file,
        Source::ChatGPT,
        vec![
            first,
            chat_page(NEXT_CHATS, json!({"items":[{"id":"b"}]})),
            chat_reply("/conversation/b"),
            archive,
        ],
    )
    .unwrap();
    assert_eq!(total(&ledger), 4);
}

#[test]
fn chat_lists_keep_earlier_coverage_when_a_later_total_shrinks() {
    for deleted in [false, true] {
        let f = Fixture::new();
        let file = f.path("state/cloud.json");
        let active = chat_page(CHATS, json!({"items":[]}));
        let head = |total| {
            chat_page(
                ARCHIVE,
                json!({"items":[{"id":"a","update_time":1}],"total":total}),
            )
        };
        let tail = chat_page(
            NEXT_ARCHIVE,
            json!({"items":[{"id":"c","update_time":1}],"total":2}),
        );
        let result = scan(
            &file,
            Source::ChatGPT,
            vec![
                active.clone(),
                head(3),
                chat_reply("/conversation/a"),
                tail.clone(),
                chat_reply("/conversation/c"),
            ],
        );
        assert!(result.is_err());
        // A fresh list can confirm a real deletion. Otherwise fetch only
        // the missing conversation and keep both completed details.
        let mut retry = vec![active, head(if deleted { 2 } else { 3 })];
        if deleted {
            retry.push(tail);
        } else {
            retry.push(chat_page(
                NEXT_ARCHIVE,
                json!({"items":[{"id":"b"},{"id":"c","update_time":1}]}),
            ));
            retry.push(chat_reply("/conversation/b"));
        }
        let ledger = scan(&file, Source::ChatGPT, retry).unwrap();
        assert_eq!(ledger.sessions.len(), if deleted { 2 } else { 3 });
    }
}

#[test]
fn chat_lists_distinguish_an_empty_probe_from_a_missing_page() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let archive = chat_page(ARCHIVE, json!({"items":[]}));
    let full = json!({"items":vec![json!({"id":"a","update_time":1});28]});
    let after_full = "/conversations?offset=28&limit=28&order=updated";
    let ledger = scan(
        &file,
        Source::ChatGPT,
        vec![
            chat_page(CHATS, full.clone()),
            chat_reply("/conversation/a"),
            chat_page(after_full, json!({"items":[]})),
            archive.clone(),
        ],
    )
    .unwrap();
    assert_eq!(total(&ledger), 2);
    let replay = scan(
        &file,
        Source::ChatGPT,
        vec![
            chat_page(CHATS, full.clone()),
            chat_page(after_full, json!({"items":[{"id":"a"}],"has_more":false})),
            archive.clone(),
        ],
    );
    assert!(replay.err().unwrap().to_string().contains("invalid"));
    let mut terminal = full;
    terminal["has_more"] = json!(false);
    scan(
        &file,
        Source::ChatGPT,
        vec![chat_page(CHATS, terminal), archive.clone()],
    )
    .unwrap();
    let error = scan(
        &file,
        Source::ChatGPT,
        vec![
            chat_page(
                CHATS,
                json!({"items":[{"id":"a","update_time":1}],"has_more":true}),
            ),
            chat_page(NEXT_CHATS, json!({"items":[]})),
            archive,
        ],
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("invalid"));
}

#[test]
fn chat_lists_reject_malformed_continuation_signals() {
    let f = Fixture::new();
    for page in [
        json!([[], null, false]),
        json!({"items":[],"has_more":"true"}),
        json!({"items":[],"total":-1}),
    ] {
        let error = scan(
            &f.path("state/cloud.json"),
            Source::ChatGPT,
            vec![chat_page(CHATS, page)],
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("invalid"));
    }
}

#[test]
fn chat_lists_only_tolerate_unsupported_archives_at_the_start() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let active = chat_page(CHATS, json!({"items":[]}));
    for status in [400, 404, 422] {
        scan(
            &file,
            Source::ChatGPT,
            vec![active.clone(), (ARCHIVE, status, String::new())],
        )
        .unwrap();
        let mut script = vec![
            active.clone(),
            chat_page(
                ARCHIVE,
                json!({"items":[{"id":"a","update_time":1}],"total":2}),
            ),
        ];
        if !file.exists() {
            script.push(chat_reply("/conversation/a"));
        }
        script.push((NEXT_ARCHIVE, status, String::new()));
        let error = scan(&file, Source::ChatGPT, script).err().unwrap();
        assert!(error.to_string().contains(&format!("HTTP {status}")));
    }
}

#[test]
fn errors_are_actionable_and_private() {
    for (status, expected) in [(401, "expired"), (403, "refused"), (200, "invalid")] {
        let f = Fixture::new();
        let file = f.path("state/cloud.json");
        let error = scan(
            &file,
            Source::ChatGPT,
            vec![(CHATS, status, "private-body".into())],
        )
        .err()
        .unwrap()
        .to_string();
        assert!(error.contains(expected));
        assert!(!error.contains("private") && !error.contains("fake"));
        assert!(!file.exists());
    }
}

#[test]
fn stopped_thoughts_count_chunks_as_output_and_ignore_non_strings() {
    for (item, expected) in [
        (
            json!({"chunks":["abcdefgh", null, 4, {"text":"ignore"}, "a"]}),
            3,
        ),
        (
            json!({"summary":"hi","content":"abcdefghijkl","chunks":["abcd"]}),
            5,
        ),
        (json!({"content":"abcd","chunks":"not an array"}), 1),
    ] {
        let detail = json!({"create_time":1700000000,"mapping":{
            "a":{"message":{"author":{"role":"user"},"content":{"parts":["abcd"]}}},
            "b":{"parent":"a","message":{"author":{"role":"assistant"},
               "content":{"content_type":"thoughts","thoughts":[item]}}}
        }});
        let rows = estimator::chatgpt(detail.to_string().as_bytes()).unwrap();
        let counts = rows.values().next().unwrap().counts;
        assert_eq!((counts.input, counts.output), (1, expected));
    }
}

#[test]
fn thought_parts_take_priority_and_hidden_chunks_are_context_only() {
    let detail = json!({"create_time":1700000000, "mapping":{
        "a":{"message":{"author":{"role":"user"},"content":{"parts":["a"]}}},
        "b":{"parent":"a","message":{"author":{"role":"assistant"},"is_hidden":true,
            "content":{"content_type":"thoughts","thoughts":[{"chunks":["abcdefgh"]}]}}},
        "c":{"parent":"b","message":{"author":{"role":"assistant"},"content":{
            "content_type":"thoughts","parts":["abcd"],"thoughts":[{"chunks":["abcd"]}],"text":"abcd"}}}
    }});
    let rows = estimator::chatgpt(detail.to_string().as_bytes()).unwrap();
    let counts = rows.values().next().unwrap().counts;
    assert_eq!((counts.input, counts.output), (3, 1));
}

#[test]
fn huge_chat_is_iterative_and_capped() {
    let f = Fixture::new();
    let mut body = String::from(
        r#"{"create_time":1700000000,"default_model_slug":"gpt-instant","mapping":{"0":{"message":{"author":{"role":"user"},"content":{"parts":[""#,
    );
    body.push_str(&"a".repeat(1_200_000));
    body.push_str(r#""]}}}"#);
    for i in 1..=10000 {
        body.push_str(&format!(r#", "{i}":{{"parent":"{}","message":{{"author":{{"role":"assistant"}},"content":{{"content_type":"text","parts":["abcd"]}}}}}}"#,i-1));
    }
    body.push_str("}}");
    let ledger = scan(
        &f.path("state/cloud.json"),
        Source::ChatGPT,
        vec![
            (
                CHATS,
                200,
                json!({"items":[{"id":"large","update_time":1}]}).to_string(),
            ),
            ("/conversation/large", 200, body),
            (ARCHIVE, 200, json!({"items":[]}).to_string()),
        ],
    )
    .unwrap();
    assert_eq!(
        total(&ledger),
        // All assistant fragments after the user share one input.
        5400 + (300000 - 54000) % 48600 + 10000
    );
}

#[test]
fn model_slots_merge_before_reset_and_late_fragments_update_settled_messages() {
    let f = Fixture::new();
    let msg = |seq, day, model, input, output| {
        json!({
            "sequence_num":seq, "created_at":format!("2025-06-{day:02}T12:00:00Z"),
            "payload":{"type":"assistant","message":{"id":"shared","model":model,
                "usage":{"input_tokens":input, "output_tokens":output}}}
        })
    };
    let result = |seq, models| {
        json!({
            "sequence_num":seq,"created_at":1748736000,
            "payload":{"type":"result","modelUsage":models}
        })
    };
    let data = json!({"data":[
        msg(1, 1, "primary", 2, 5),
        msg(2, 1, "helper", 4, 0),
        result(3, json!({"primary":{"inputTokens":3, "outputTokens":1},
                         "primary[1m]":{"inputTokens":5, "outputTokens":1}})),
        result(4, json!({"primary":{"inputTokens":10, "outputTokens":3}})),
        msg(5, 2, "primary", 1, 9),
        result(6, json!({})),
        result(7, json!({"primary":{"inputTokens":12, "outputTokens":4}}))
    ]});
    let ledger = scan(
        &f.path("state/cloud.json"),
        Source::Claude,
        vec![
            profile(),
            (
                LIST,
                200,
                json!({"data":[{"id":"run","last_event_sequence":7}]}).to_string(),
            ),
            (
                "/v1/code/sessions/run/events?limit=500",
                200,
                data.to_string(),
            ),
        ],
    )
    .unwrap();
    let rows = &ledger.sessions.values().next().unwrap().rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].day, "2025-06-01");
    assert_eq!(rows[0].usage.counts.input, 22);
    assert_eq!(rows[0].usage.counts.output, 7);
    assert_eq!(rows[1].model, "helper");
    assert_eq!(rows[1].usage.counts.input, 4);
    assert_eq!(rows[2].day, "2025-06-02");
    assert_eq!(rows[2].usage.counts.output, 6);
    assert_eq!(total(&ledger), 39);
}

#[test]
fn excess_follows_the_last_fragment_in_each_process() {
    let message = |day, id, output| {
        json!({"created_at":format!("2025-06-{day:02}T01:00:00Z"),"payload":{
            "type":"assistant","message":{"id":id,"model":"main","usage":{"output_tokens":output}}
        }})
    };
    let result = |day, output| {
        json!({"created_at":format!("2025-06-{day:02}T02:00:00Z"),"payload":{
            "type":"result","modelUsage":{"main":{"outputTokens":output}}
        }})
    };
    let replay = |final_output| {
        let events = [
            message(1, "first", 8),
            result(1, 8),
            message(2, "second", 7),
            message(3, "first", 11),
            result(4, final_output),
        ];
        let rows = claude::replay(
            events
                .into_iter()
                .rev()
                .map(|e| serde_json::from_value(e).unwrap())
                .collect(),
        );
        rows.into_iter()
            .map(|((day, _), usage)| (day, usage.counts.output))
            .collect::<Vec<_>>()
    };
    let day = |n, tokens| (format!("2025-06-{n:02}"), tokens);
    // A continuation puts the entire excess on the late fragment's day.
    assert_eq!(replay(15), [day(1, 8), day(3, 3), day(4, 7)]);
    // A reset leaves the second message in a process of its own.
    assert_eq!(replay(5), [day(1, 8), day(2, 2), day(3, 3), day(4, 5)]);
}

#[test]
fn a_truncated_event_list_does_not_replace_a_session() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let list = |seq| {
        (
            LIST,
            200,
            json!({"data":[{"id":"work","last_event_sequence_num":seq}]}).to_string(),
        )
    };
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    let page = json!({"data":[{"created_at":1700000000000u64,"payload":{"type":"result",
        "modelUsage":{"alpha":{"inputTokens":17}}}}]});
    scan(
        &file,
        Source::Claude,
        vec![profile(), list(1), (EVENTS, 200, page.to_string())],
    )
    .unwrap();
    let original = fs::read(&file).unwrap();
    let partial = json!({"data":[],"next_cursor":"loop"});
    assert!(
        scan(
            &file,
            Source::Claude,
            vec![
                profile(),
                list(2),
                (EVENTS, 200, partial.to_string()),
                (
                    "/v1/code/sessions/work/events?limit=500&cursor=loop",
                    200,
                    partial.to_string()
                )
            ]
        )
        .is_err()
    );
    assert_eq!(original, fs::read(&file).unwrap());
}

#[test]
fn report_groups_days_and_marks_only_chat_estimates() {
    let f = Fixture::new();
    let mut state = State::open(f.path("state/cloud.json")).unwrap();
    for source in [Source::Claude, Source::ChatGPT] {
        let (key, revision) = state
            .pending(source, "account", "conversation", Some("a"))
            .unwrap();
        let rows = ["2025-02-01", "2025-02-02"]
            .into_iter()
            .map(|day| {
                (
                    (day.to_string(), "example".to_string()),
                    RequestTotals {
                        counts: Counts {
                            input: 10,
                            cache_write: 1,
                            cache_read: 2,
                            output: 3,
                        },
                        ..Default::default()
                    },
                )
            })
            .collect();
        state
            .commit(source, key, revision, state::Progress::default(), rows)
            .unwrap();
    }
    let ledger = &state.ledger;
    let monthly = report_json(group(ledger, false), false);
    assert_eq!(monthly.as_array().unwrap().len(), 2);
    assert_eq!(monthly[0]["month"], "2025-02");
    assert_eq!(monthly[0]["estimated"], false);
    assert_eq!(monthly[0]["totalTokens"], 32);
    assert_eq!(monthly[1]["estimated"], true);
    assert_eq!(monthly[1]["source"], "ChatGPT ≈");
    assert_eq!(monthly[1]["rule"], 2);
    let daily = report_json(group(ledger, true), true);
    assert_eq!(daily.as_array().unwrap().len(), 4);
    assert_eq!(daily[0]["day"], "2025-02-01");
    assert_eq!(daily[2]["totalTokens"], 16);
}

#[test]
fn concurrent_scans_and_incomplete_writes_leave_the_last_good_snapshot() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let mut state = State::open(file.clone()).unwrap();
    let source = Source::ChatGPT;
    let (key, revision) = state
        .pending(source, "test", "chat", Some("unchanged"))
        .unwrap();
    state
        .commit(
            source,
            key.clone(),
            revision,
            state::Progress::default(),
            Rows::new(),
        )
        .unwrap();
    let original = fs::read(&file).unwrap();
    assert!(State::open(file.clone()).is_err());
    assert!(state::forget(&file).is_err());
    state.ledger.sessions.get_mut(&key).unwrap().rule = 1;
    assert!(
        state
            .pending(source, "test", "chat", Some("unchanged"))
            .is_some()
    );
    fs::write(file.with_extension("tmp"), b"partial").unwrap();
    assert!(
        state
            .commit(source, key, None, state::Progress::default(), Rows::new())
            .is_err()
    );
    drop(state);
    let _ = State::open(file.clone()).unwrap();
    assert_eq!(original, fs::read(&file).unwrap());
    assert!(!file.with_extension("tmp").exists());
    fs::write(&file, b"{").unwrap();
    assert!(State::open(file.clone()).is_err());
    state::forget(&file).unwrap();
    assert!(!file.exists());
}

fn fixture_event(index: usize, item: &Value) -> Value {
    let (date, payload) = match item[0].as_str().unwrap() {
        "i" => (&item[1], json!({"type":"system","subtype":"init"})),
        "m" => (
            &item[2],
            json!({"type":"assistant","message":{
                "id":item[1].to_string(), "model":item[3],
                "usage":{"input_tokens":item[4], "cache_creation_input_tokens":item[5],
                    "cache_read_input_tokens":item[6],"output_tokens":item[7]}
            }}),
        ),
        "r" => {
            let mut models = serde_json::Map::new();
            for (model, c) in item[2].as_object().unwrap() {
                models.insert(model.clone(),json!({"inputTokens":c[0],
                    "cacheCreationInputTokens":c[1],"cacheReadInputTokens":c[2],"outputTokens":c[3]}));
            }
            (&item[1], json!({"type":"result","modelUsage":models}))
        }
        _ => unreachable!(),
    };
    json!({"sequence_num":index,"created_at":date,"payload":payload})
}

#[test]
fn cloud_vectors_survive_out_of_order_pages_and_replayed_results() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../../../tests/fixtures/cloud-sessions.json")).unwrap();
    for case in cases {
        let mut events = case["events"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, item)| fixture_event(i, item))
            .collect::<Vec<_>>();
        events.extend_from_within(..);
        events.rotate_left(1);
        events.reverse();
        let rows = claude::replay(serde_json::from_value(json!(events)).unwrap());
        let expected = case["expected"].as_array().unwrap();
        assert_eq!(rows.len(), expected.len(), "{}", case["name"]);
        for row in expected {
            let key = (
                row["day"].as_str().unwrap().to_owned(),
                row["model"].as_str().unwrap().to_owned(),
            );
            assert_eq!(
                rows[&key].counts,
                serde_json::from_value(row.clone()).unwrap(),
                "{}",
                case["name"]
            );
        }
    }
}

#[test]
fn timestamps_order_results_with_missing_sequences_and_overlapping_pages() {
    let result = |id, stamp, value| {
        json!({"created_at":stamp,"event_id":id,
        "type":"result","modelUsage":{"test":{"inputTokens":value}}})
    };
    let mut first = result("a", "2025-05-31T20:00:00-07:00", 10);
    first["sequence_num"] = json!(1);
    let next = result("b", "2025-06-01T03:01:00Z", 20);
    let reset = result("c", "2025-06-01T03:02:00Z", 4);
    let events = json!([first, reset, next, first, next, reset]);
    let rows = claude::replay(serde_json::from_value(events).unwrap());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.values().next().unwrap().counts.input, 24);
}

#[test]
fn request_tiers_survive_fragmentation_cache_reuse_and_cloud_snapshots() {
    let detail = json!({"create_time":1700000000, "default_model_slug":"gpt-5.4-pro", "mapping":{
        "a":{"message":{"author":{"role":"user"},"content":{"parts":["abcd".repeat(150000)]}}},
        "b":{"parent":"a","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["abcd"]}}},
        "c":{"parent":"b","message":{"author":{"role":"user"},"content":{"parts":["abcd".repeat(149999)]}}},
        "d":{"parent":"c","message":{"author":{"role":"assistant"},"content":{"content_type":"thoughts","thoughts":["abcd"]}}},
        "e":{"parent":"d","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["abcd"]}}}
    }});
    let rows = estimator::chatgpt(detail.to_string().as_bytes()).unwrap();
    let usage = rows.values().next().unwrap();
    assert_eq!(usage.counts.input, 300000);
    assert_eq!(usage.counts.output, 3);
    assert_eq!(
        usage.long_requests,
        Counts {
            input: 150000,
            cache_read: 150000,
            output: 2,
            cache_write: 0
        }
    );
    assert_eq!(usage.marginal, Counts::default());

    let message = |id| {
        json!({"type":"assistant", "created_at":1700000000,
        "message":{"id":id,"model":"claude-sonnet-4","usage":{"input_tokens":150000}}})
    };
    let result = json!({"type":"result","created_at":1700000001,
        "modelUsage":{"claude-sonnet-4":{"inputTokens":300000}}});
    let rows = claude::replay(
        serde_json::from_value(json!([result, message("m2"), message("m1")])).unwrap(),
    );
    let usage = rows.values().next().unwrap();
    assert_eq!(usage.counts.input, 300000);
    assert_eq!(usage.marginal, Counts::default());
    assert_eq!(usage.long_requests, Counts::default());
}

#[test]
fn claude_marginal_rates_follow_requests_split_between_results_and_message_excess() {
    let message = |seq, id, count| {
        json!({"sequence":seq, "created_at":"2026-01-01T01:00:00Z",
        "type":"assistant","message":{"model":"example","id":id,"usage":{"input_tokens":count}}})
    };
    let result = |seq, day, count| {
        json!({"sequence":seq,"created_at":format!("2026-01-{day:02}T00:00:00Z"),
        "type":"result","modelUsage":{"example":{"inputTokens":count}}})
    };
    // Two requests each read 250k. The first result has not caught up,
    // and the second still misses the final 100k at the end of the run.
    let events = json!([
        message(1, "a", 250_000),
        result(2, 2, 200_000),
        message(3, "b", 250_000),
        result(4, 3, 400_000)
    ]);
    let rows = claude::replay(serde_json::from_value(events).unwrap());
    let prices = rows
        .values()
        .map(|r| (r.counts.input, r.marginal.input))
        .collect::<Vec<_>>();
    assert_eq!(prices, [(100_000, 50_000), (200_000, 0), (200_000, 50_000)]);
}

#[test]
fn an_older_claude_copy_cannot_hide_a_new_sequence_or_replace_newer_history() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    const NEXT: &str = "/v1/code/sessions?limit=100&cursor=more";
    let old = json!({"id":"work","last_event_sequence_num":1});
    let new = json!({"id":"work","last_event_sequence_num":0,"last_event_sequence":"2"});
    let list = |data: Value| (LIST, 200, json!({"data":data}).to_string());
    let history = |sequence, input| {
        (
            EVENTS,
            200,
            json!({"data":[{"sequence_num":sequence,"created_at":1700000000,
            "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}]})
            .to_string(),
        )
    };
    for pages in [
        vec![list(json!([old, new]))],
        vec![
            (
                LIST,
                200,
                json!({"data":[old],"next_cursor":"more"}).to_string(),
            ),
            (NEXT, 200, list(json!([new])).2),
        ],
    ] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let run = |script| scan(&file, Source::Claude, script);
        let first = run(vec![profile(), list(json!([old])), history(1, 17)]).unwrap();
        assert_eq!(total(&first), 17);
        let mut overlapping = vec![profile()];
        overlapping.extend(pages);
        // Interrupted before events. A cache hit on the older copy cannot
        // make this a successful scan.
        assert!(run(overlapping.clone()).is_err());
        let mut retry = overlapping.clone();
        retry.push(history(2, 34));
        assert_eq!(total(&run(retry).unwrap()), 34);
        assert_eq!(total(&run(overlapping).unwrap()), 34);
        let saved = fs::read(&file).unwrap();
        assert!(run(vec![profile(), list(json!([old]))]).is_err());
        assert_eq!(fs::read(&file).unwrap(), saved);
    }
}

#[test]
fn a_newer_unnumbered_claude_completion_can_replace_a_numbered_cache_hit() {
    let old = json!({"id":"work","session_status":"completed","last_event_sequence_num":5,"updated_at":1700000100});
    let new = json!({"id":"work","session_status":"completed","updated_at":1700000300});
    let list = |data: Value| (LIST, 200, json!({"data":data}).to_string());
    let history = |sequence, input| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":[{"sequence_num":sequence,"created_at":1700000000,
            "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}]})
            .to_string(),
        )
    };
    for rows in [json!([old, new]), json!([new, old])] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let run = |script| total(&scan(&file, Source::Claude, script).unwrap());
        assert_eq!(run(vec![profile(), list(json!([old])), history(5, 17)]), 17);
        // A failed download must not stamp the newer completion as read.
        let retry = vec![profile(), list(rows.clone())];
        assert!(scan(&file, Source::Claude, retry).is_err());
        assert_eq!(run(vec![profile(), list(rows.clone()), history(6, 31)]), 31);
        assert_eq!(run(vec![profile(), list(rows)]), 31);
        assert!(
            scan(
                &file,
                Source::Claude,
                vec![
                    profile(),
                    list(json!([
                        {"id":"work","last_event_sequence_num":4}
                    ]))
                ]
            )
            .is_err()
        );
    }
}

#[test]
fn submillisecond_claude_edits_on_another_page_invalidate_the_saved_revision() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let entry = |time| json!({"id":"work","updated_at":1700000000,"last_event_at":time});
    let a = entry("2026-01-02T10:00:00.110111Z");
    let b = entry("2026-01-02T10:00:00.110999Z");
    let history = |n| {
        ("/v1/code/sessions/work/events?limit=500",200,json!({"data":[
        {"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":n}}}}
    ]}).to_string())
    };
    let first = (LIST, 200, json!({"data":[a]}).to_string());
    let old = scan(&file, Source::Claude, vec![profile(), first, history(10)]).unwrap();
    assert_eq!(total(&old), 10);
    let more = (LIST, 200, json!({"data":[a],"next_cursor":"p"}).to_string());
    let newer = (
        "/v1/code/sessions?limit=100&cursor=p",
        200,
        json!({"data":[b]}).to_string(),
    );
    let changed = scan(
        &file,
        Source::Claude,
        vec![profile(), more, newer, history(33)],
    )
    .unwrap();
    assert_eq!(total(&changed), 33);
}

#[test]
fn a_trailing_system_event_cannot_validate_a_regressed_session_listing() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let list = |n| {
        (
            LIST,
            200,
            json!({"data":[{"id":"work","last_event_sequence":n}]}).to_string(),
        )
    };
    let history = ("/v1/code/sessions/work/events?limit=500",200,json!({"data":[
        {"sequence_num":10,"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":99}}}},
        {"sequence_num":15,"payload":{"type":"system"}}
    ]}).to_string());
    let original = scan(
        &file,
        Source::Claude,
        vec![profile(), list(15), history.clone()],
    )
    .unwrap();
    assert_eq!(total(&original), 99);
    let err = scan(&file, Source::Claude, vec![profile(), list(12)])
        .err()
        .unwrap();
    assert!(err.to_string().contains("listing"));
    let current = scan(&file, Source::Claude, vec![profile(), list(15)]).unwrap();
    assert_eq!(total(&current), 99);
    let timestamp_only = (
        LIST,
        200,
        json!({"data":[{"id":"work","updated_at":1700000000}]}).to_string(),
    );
    let unnumbered = scan(
        &file,
        Source::Claude,
        vec![profile(), timestamp_only, history],
    )
    .unwrap();
    assert_eq!(total(&unnumbered), 99);
    let saved = fs::read(&file).unwrap();
    let err = scan(&file, Source::Claude, vec![profile(), list(12)])
        .err()
        .unwrap();
    assert!(err.to_string().contains("listing"));
    assert_eq!(fs::read(&file).unwrap(), saved);
}

#[test]
fn a_system_tail_does_not_hide_a_missing_usage_event() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let list = |time| {
        (
            LIST,
            200,
            json!({"data":[
                {"id":"work","last_event_sequence":5,"updated_at":100},
                {"id":"work","updated_at":time}
            ]})
            .to_string(),
        )
    };
    let history = |sequence, input| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":[
                {"sequence_num":sequence,"created_at":1700000000,
                 "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}},
                {"sequence_num":6,"created_at":1700000001,"payload":{"type":"result","modelUsage":{}}},
            {"sequence_num":7,"created_at":1700000002,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":0}}}},
            {"sequence_num":8,"payload":{"type":"system"}}
            ]})
            .to_string(),
        )
    };
    let run = |time, sequence, input| {
        scan(
            &file,
            Source::Claude,
            vec![profile(), list(time), history(sequence, input)],
        )
    };
    assert_eq!(total(&run(300, 5, 31).unwrap()), 31);
    let saved = fs::read(&file).unwrap();
    assert!(run(200, 4, 17).is_err());
    assert!(run(400, 4, 17).is_err());
    assert_eq!(fs::read(&file).unwrap(), saved);
    // Accept corrections when a complete response reaches the saved usage event.
    assert_eq!(total(&run(400, 5, 27).unwrap()), 27);
}

#[test]
fn overlapping_claude_pages_validate_the_whole_list_before_saving_a_history() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let run =
        |sequence, input| {
            scan(
                &file,
                Source::Claude,
                vec![
                profile(),
                (LIST, 200, json!({"data":[
                    {"id":"work","last_event_sequence_num":1,"updated_at":200}
                ],"next_cursor":"p2"}).to_string()),
                ("/v1/code/sessions?limit=100&cursor=p2", 200, json!({"data":[
                    {"id":"work","last_event_sequence_num":2,"updated_at":100},
                    {"id":"work","last_event_sequence_num":"0","last_event_sequence":"2"}
                ]}).to_string()),
                ("/v1/code/sessions/work/events?limit=500", 200, json!({"data":[
                    {"sequence_num":sequence,"created_at":1700000000,
                     "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}
                ]}).to_string()),
            ],
            )
        };
    let error = run(1, 17).err().unwrap();
    assert!(error.to_string().contains("session history"));
    assert!(
        State::open(file.clone())
            .unwrap()
            .ledger
            .sessions
            .is_empty()
    );
    assert_eq!(total(&run(2, 34).unwrap()), 34);
}

#[test]
fn stale_or_truncated_claude_history_preserves_the_last_session_until_retry() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let list = |seq| {
        (
            LIST,
            200,
            json!({"data":[{"id":"work","last_event_sequence_num":seq}]}).to_string(),
        )
    };
    let result = |seq, input| {
        json!({"sequence_num":seq,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"model":{"inputTokens":input}}}})
    };
    let page = |value: Value| (EVENTS, 200, value.to_string());
    let first = scan(
        &file,
        Source::Claude,
        vec![profile(), list(7), page(json!({"data":[result(7,100)]}))],
    )
    .unwrap();
    assert_eq!(total(&first), 100);
    let saved = fs::read(&file).unwrap();
    for partial in [
        json!({"data":[result(6,20)]}),
        json!({"data":[]}),
        json!({"data":[result(8,20)], "has_more":true}),
        json!({"data":[result(8,20)], "has_more":true,"next_cursor":"   "}),
    ] {
        assert!(
            scan(
                &file,
                Source::Claude,
                vec![profile(), list(8), page(partial)]
            )
            .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), saved);
    }

    // The session list overlaps and so do the event pages. The final
    // sequence is metadata. It still proves the stream reached the marker.
    let newest = (
        LIST,
        200,
        json!({"data":[{"id":"work","last_event_sequence":"8"}],"next_cursor":"p2"}).to_string(),
    );
    let older = ("/v1/code/sessions?limit=100&cursor=p2", 200, list(7).2);
    let first_page = page(json!({"data":[
        {"sequence":"8","payload":{"type":"system"}},result(7,140)
    ],"has_more":true,"next_cursor":"old"}));
    let next_page = (
        "/v1/code/sessions/work/events?limit=500&cursor=old",
        200,
        json!({"data":[result(7,140),result(6,100)]}).to_string(),
    );
    let complete = scan(
        &file,
        Source::Claude,
        vec![profile(), newest, older, first_page, next_page],
    )
    .unwrap();
    assert_eq!(total(&complete), 140);
    let unchanged = scan(&file, Source::Claude, vec![profile(), list(8)]).unwrap();
    assert_eq!(total(&unchanged), 140);
}

#[test]
fn cached_active_chats_can_have_an_updated_or_unstamped_archive_copy() {
    let list = |path, stamp| {
        let body = format!(r#"{{"items":[{{"id":"a","update_time":{stamp}}}]}}"#);
        (path, 200, body)
    };
    let empty = chat_page(ARCHIVE, json!({"items":[]}));
    let original = "1700000000.123456701";
    for stamp in ["1700000000.123456702", "false"] {
        let f = Fixture::new();
        let file = f.path("state/cloud.json");
        let first = scan(
            &file,
            Source::ChatGPT,
            vec![
                list(CHATS, original),
                chat_reply("/conversation/a"),
                empty.clone(),
            ],
        )
        .unwrap();
        assert_eq!(total(&first), 2);
        let mut longer = chat_reply("/conversation/a");
        longer.2 = longer.2.replace("\"ok\"", "\"abcdefghijklmnop\"");
        let next = scan(
            &file,
            Source::ChatGPT,
            vec![list(CHATS, original), list(ARCHIVE, stamp), longer],
        )
        .unwrap();
        assert_eq!(total(&next), 5);
        if stamp != "false" {
            let stable = scan(
                &file,
                Source::ChatGPT,
                vec![list(CHATS, stamp), list(ARCHIVE, stamp)],
            )
            .unwrap();
            assert_eq!(total(&stable), 5);
        }
    }
}

#[test]
fn chat_metadata_rejects_positional_arrays() {
    for body in [r#"[[],false,0]"#, r#"{"items":[["a",1700000000]]}"#] {
        let f = Fixture::new();
        let file = f.path("state/cloud.json");
        let error = scan(&file, Source::ChatGPT, vec![(CHATS, 200, body.to_owned())])
            .err()
            .unwrap();
        assert!(error.to_string().contains("conversation metadata"));
    }
}

#[test]
fn rounded_chat_checkpoints_need_one_successful_decimal_read() {
    for (before, current, recheck) in [
        ("1699999999.999999999", "1700000000.0", true),
        ("1700000000.099999999", "1700000000.1", true),
        ("1700000000.1", "1700000000.1", true),
        ("1700000000", "1700000000", false),
        (r#""1700000000.1""#, r#""1700000000.1""#, false),
    ] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let source = Source::ChatGPT;
        // Earlier readers serialized a parsed number before saving its revision.
        let old = serde_json::from_str::<Value>(before).unwrap().to_string();
        assert_eq!(old, current);
        let mut state = State::open(file.clone()).unwrap();
        let (key, revision) = state
            .pending(source, "fake-account", "a", Some(&old))
            .unwrap();
        let rows = estimator::chatgpt(chat_reply("/conversation/a").2.as_bytes()).unwrap();
        state
            .commit(source, key, revision, state::Progress::default(), rows)
            .unwrap();
        drop(state);

        let page = (
            CHATS,
            200,
            format!(r#"{{"items":[{{"id":"a","update_time":{current}}}]}}"#),
        );
        let archive = chat_page(ARCHIVE, json!({"items":[]}));
        let mut requests = vec![page.clone()];
        if recheck {
            let saved = fs::read(&file).unwrap();
            let failed = vec![page.clone(), ("/conversation/a", 500, String::new())];
            assert!(scan(&file, source, failed).is_err());
            assert_eq!(fs::read(&file).unwrap(), saved);
            requests.push(chat_reply_with_text("/conversation/a", "abcdefghijklmnop"));
        }
        requests.push(archive.clone());
        let recovered = scan(&file, source, requests).unwrap();
        let cached = scan(&file, source, vec![page, archive]).unwrap();
        assert_eq!(total(&recovered), if recheck { 5 } else { 2 });
        assert_eq!(total(&cached), total(&recovered));
    }
}

#[test]
fn only_valid_chat_update_times_can_skip_a_second_detail_read() {
    let archive = (ARCHIVE, 200, json!({"items":[]}).to_string());
    let detail = |text: &str| chat_reply_with_text("/conversation/a", text);
    for (stamp, reusable) in [
        (Value::Null, false),
        (json!(true), false),
        (json!({}), false),
        (json!([]), false),
        (json!(0), false),
        (json!(-1), false),
        (json!(1e18), false),
        (json!("not a date"), false),
        (json!("2024-02-31T00:00:00Z"), false),
        (json!(1700000000.125), true),
        (json!(1700000000123_i64), true),
        (json!("1700000000.125"), true),
        (json!("2024-02-29T17:00:00.000123Z"), true),
    ] {
        let fixture = Fixture::new();
        let path = fixture.path("state/cloud.json");
        let list = |time: &Value| {
            let page = json!({"items":[{"id":"a","create_time":1600000000,"update_time":time}]});
            (CHATS, 200, page.to_string())
        };
        let first = scan(
            &path,
            Source::ChatGPT,
            vec![list(&stamp), detail("abcd"), archive.clone()],
        )
        .unwrap();
        assert_eq!(total(&first), 2);
        let entry = first.sessions.values().next().unwrap();
        assert_eq!(entry.revision.is_some(), reusable, "{stamp}");
        let mut retry = vec![list(&stamp)];
        if !reusable {
            retry.push(detail("abcdefghijklmnop"));
        }
        retry.push(archive.clone());
        let second = scan(&path, Source::ChatGPT, retry).unwrap();
        assert_eq!(total(&second), if reusable { 2 } else { 5 }, "{stamp}");
        let newer = json!("2024-02-29T17:00:00.000124Z");
        let changed = scan(
            &path,
            Source::ChatGPT,
            vec![
                list(&newer),
                detail("abcdefghijklmnopqrst"),
                archive.clone(),
            ],
        )
        .unwrap();
        assert_eq!(total(&changed), 6);
    }
}

#[test]
fn incomplete_chat_trees_keep_the_previous_revision_and_do_not_block_other_chats() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let list = |version| {
        (
            CHATS,
            200,
            json!({"items":[{"id":"a","update_time":version}]}).to_string(),
        )
    };
    let detail = |tree: Value| ("/conversation/a", 200, tree.to_string());
    let archive = (ARCHIVE, 200, json!({"items":[]}).to_string());
    let full = json!({"create_time":1700000000,"mapping":{
        "user":{"message":{"author":{"role":"user"},"content":{"parts":["abcdefgh"]}}},
        "reply":{"parent":"user","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["ok"]}}}
    }});
    let first = scan(
        &file,
        Source::ChatGPT,
        vec![list(1), detail(full.clone()), archive.clone()],
    )
    .unwrap();
    assert_eq!(total(&first), 3);
    let saved = fs::read(&file).unwrap();
    let mut future = full.clone();
    future["mapping"]["new"] = json!({"parent":"reply","message":{
        "author":{"role":"assistant"},"content":{"content_type":"future_answer","parts":["abcd"]}}});
    let mut missing_body = future.clone();
    missing_body["mapping"]["new"]["message"]["content"] = json!({"content_type":"text"});
    let mut missing_ancestor = full.clone();
    missing_ancestor["mapping"]["reply"]["parent"] = json!("missing");
    for partial in [
        missing_body,
        missing_ancestor,
        json!({"mapping":{}}),
        json!({"mapping":{"user":full["mapping"]["user"]}}),
        future.clone(),
    ] {
        let result = scan(
            &file,
            Source::ChatGPT,
            vec![list(2), detail(partial), archive.clone()],
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), saved);
    }
    let both = (
        CHATS,
        200,
        json!({"items":[{"id":"a","update_time":2},{"id":"b","update_time":1}]}).to_string(),
    );
    assert!(
        scan(
            &file,
            Source::ChatGPT,
            vec![
                both.clone(),
                detail(future.clone()),
                ("/conversation/b", 200, full.to_string()),
                archive.clone()
            ]
        )
        .is_err()
    );
    assert_eq!(
        total(
            &turbotokens_adapter_all::cloud::read(&file)
                .unwrap()
                .unwrap()
        ),
        6
    );
    // The same list revision retries only the incomplete tree. A recognized
    // UI-only node remains harmless to otherwise complete snapshots.
    future["mapping"]["new"]["message"]["content"] = json!({"content_type":"text","text":"abcd"});
    future["mapping"]["recap"] = json!({"parent":"new","message":{
        "author":{"role":"assistant"},"content":{"content_type":"reasoning_recap","parts":["ignored"]}}});
    let restored = scan(
        &file,
        Source::ChatGPT,
        vec![both.clone(), detail(future), archive.clone()],
    )
    .unwrap();
    assert_eq!(total(&restored), 7);
    let unchanged = scan(&file, Source::ChatGPT, vec![both, archive]).unwrap();
    assert_eq!(total(&unchanged), 7);
}

#[test]
fn claude_reserves_enough_usage_for_a_missing_message_after_growth() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let list = |seq, status| {
        (
            LIST,
            200,
            json!({"data":[
                {"id":"work","session_status":status,"last_event_sequence_num":seq}
            ]})
            .to_string(),
        )
    };
    let message = |sequence, id, input| {
        json!({"sequence_num":sequence,"created_at":1700000000,
        "payload":{"type":"assistant","message":{"id":id,"model":"main","usage":{"input_tokens":input}}}})
    };
    let system = |n| json!({"sequence_num":n,"payload":{"type":"system"}});
    let history = |events| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":events}).to_string(),
        )
    };
    let result = |n, input| {
        json!({"sequence_num":n,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}})
    };
    let shifted = fixture.path("state/shifted.json");
    let moved_read = |seq, status, events| {
        scan(
            &shifted,
            Source::Claude,
            vec![profile(), list(seq, status), history(events)],
        )
    };
    assert_eq!(
        total(&moved_read(1, "idle", json!([message(1, "x", 10)])).unwrap()),
        10
    );
    let mut placeholder = message(3, "unrelated", 0);
    placeholder.as_object_mut().unwrap().remove("sequence_num");
    assert!(moved_read(2, "completed", json!([message(2, "x", 1), placeholder])).is_err());
    let mut helper = message(3, "other", 1);
    helper.as_object_mut().unwrap().remove("sequence_num");
    assert!(moved_read(2, "completed", json!([message(2, "x", 1), helper])).is_err());
    assert_eq!(
        total(&moved_read(2, "idle", json!([message(2, "x", 11)])).unwrap()),
        11
    );
    assert!(moved_read(3, "completed", json!([message(2, "x", 1), system(3)])).is_err());
    assert_eq!(
        total(
            &moved_read(
                3,
                "completed",
                json!([message(1, "x", 10), message(2, "x", 1), system(3)])
            )
            .unwrap()
        ),
        10
    );
    let split = fixture.path("state/fragment.json");
    let first_read = json!([
        message(1, "a", 10),
        message(2, "b", 0),
        result(3, 10),
        message(4, "b", 5),
        system(6)
    ]);
    assert_eq!(
        total(
            &scan(
                &split,
                Source::Claude,
                vec![profile(), list(6, "idle"), history(first_read)]
            )
            .unwrap()
        ),
        15
    );
    let skipped = json!([message(1, "a", 10), result(3, 10), result(7, 6), system(8)]);
    assert!(
        scan(
            &split,
            Source::Claude,
            vec![profile(), list(8, "completed"), history(skipped)]
        )
        .is_err()
    );
    let moved = json!([
        message(1, "a", 10),
        result(3, 10),
        message(4, "b", 5),
        result(7, 6),
        system(8)
    ]);
    assert!(
        scan(
            &split,
            Source::Claude,
            vec![profile(), list(8, "completed"), history(moved)]
        )
        .is_err()
    );
    let restored = json!([
        message(1, "a", 10),
        message(2, "b", 0),
        result(3, 10),
        message(4, "b", 5),
        result(7, 6),
        system(8)
    ]);
    assert_eq!(
        total(
            &scan(
                &split,
                Source::Claude,
                vec![profile(), list(8, "completed"), history(restored)]
            )
            .unwrap()
        ),
        21
    );
    let first = message(1, "a", 10);
    let run = |steps| scan(&file, Source::Claude, steps);
    let seed = run(vec![
        profile(),
        list(6, "idle"),
        history(json!([first, result(2, 10), message(3, "b", 5), system(6)])),
    ])
    .unwrap();
    assert_eq!(total(&seed), 15);
    let prior = fs::read(&file).unwrap();
    // Six tokens from another process cannot settle this process's gap.
    let reset = run(vec![
        profile(),
        list(8, "completed"),
        history(json!([
            first,
            result(2, 10),
            message(4, "c", 5),
            result(5, 15),
            result(7, 6),
            system(8)
        ])),
    ]);
    assert!(reset.is_err());
    assert_eq!(fs::read(&file).unwrap(), prior);
    let complete = |growth, amount| {
        run(vec![
            profile(),
            list(8, "completed"),
            history(json!([
                first,
                result(2, 10),
                growth,
                result(5, amount),
                system(8)
            ])),
        ])
    };
    for growth in [message(4, "a", 15), message(4, "c", 5)] {
        for amount in [15, 19] {
            assert!(complete(growth.clone(), amount).is_err());
            assert_eq!(fs::read(&file).unwrap(), prior);
        }
    }
    assert_eq!(total(&complete(message(4, "a", 15), 20).unwrap()), 20);
    assert_eq!(
        total(&run(vec![profile(), list(8, "completed")]).unwrap()),
        20
    );
}

#[test]
fn claude_retries_when_an_earlier_message_disappears_before_completion() {
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let list = |seq, status| {
        (
            LIST,
            200,
            json!({"data":[
                {"id":"work","session_status":status,"last_event_sequence_num":seq}
            ]})
            .to_string(),
        )
    };
    let message = |sequence, id, input| {
        json!({"sequence_num":sequence,"created_at":1700000000,
        "payload":{"type":"assistant","message":{"id":id,"model":"main","usage":{"input_tokens":input}}}})
    };
    let system = |n| json!({"sequence_num":n,"payload":{"type":"system"}});
    let history = |events| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":events}).to_string(),
        )
    };
    let first = message(4, "a", 17);
    let last = message(5, "b", 14);
    let run = |steps| scan(&file, Source::Claude, steps);
    let seed = run(vec![
        profile(),
        list(6, "idle"),
        history(json!([first, last, system(6)])),
    ])
    .unwrap();
    assert_eq!(total(&seed), 31);
    let prior = fs::read(&file).unwrap();
    let partial = run(vec![
        profile(),
        list(8, "completed"),
        history(json!([last, system(8)])),
    ]);
    assert!(partial.is_err());
    assert_eq!(fs::read(&file).unwrap(), prior);
    let gap = run(vec![
        profile(),
        list(8, "completed"),
        history(json!([last, message(7, "c", 9), system(8)])),
    ]);
    assert!(gap.is_err());
    assert_eq!(fs::read(&file).unwrap(), prior);
    let mut unnumbered = message(7, "unrelated", 9);
    unnumbered.as_object_mut().unwrap().remove("sequence_num");
    let result = |input, output| {
        json!({"sequence_num":7,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input,"outputTokens":output}}}})
    };
    for event in [
        unnumbered,
        message(5, "a", 17),
        message(4, "unrelated", 17),
        result(14, 0),
        result(0, 70),
    ] {
        let incomplete = run(vec![
            profile(),
            list(8, "completed"),
            history(json!([system(8), last, event])),
        ]);
        assert!(incomplete.is_err());
        assert_eq!(fs::read(&file).unwrap(), prior);
    }
    let retry = run(vec![
        profile(),
        list(8, "completed"),
        history(json!([system(8), last, first])),
    ])
    .unwrap();
    assert_eq!(total(&retry), 31);
    assert_eq!(
        total(&run(vec![profile(), list(8, "completed")]).unwrap()),
        31
    );
    let revision = run(vec![
        profile(),
        list(9, "completed"),
        history(json!([system(9), message(7, "a", 21), last])),
    ])
    .unwrap();
    assert_eq!(total(&revision), 35);
    let covered = json!({"sequence_num":10,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":35}}}});
    let complete = run(vec![
        profile(),
        list(10, "completed"),
        history(json!([covered])),
    ])
    .unwrap();
    assert_eq!(total(&complete), 35);
}

#[test]
fn claude_rechecks_idle_sessions_that_finish_before_the_list_marker_advances() {
    let history = |sequence, input| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":[{"sequence_num":sequence,"created_at":1700000000,
            "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}]})
            .to_string(),
        )
    };
    for numbered in [false, true] {
        for state in ["idle", "paused", "ACTIVE"] {
            let fixture = Fixture::new();
            let file = fixture.path("state/cloud.json");
            let list = |status| {
                let mut row = json!({"id":"work","session_status":status,"updated_at":1700000000});
                if numbered {
                    row["last_event_sequence_num"] = json!(5);
                }
                (LIST, 200, json!({"data":[row]}).to_string())
            };
            let run = |script| scan(&file, Source::Claude, script);
            let first = run(vec![profile(), list(state), history(5, 17)]).unwrap();
            assert_eq!(total(&first), 17);
            assert_eq!(total(&run(vec![profile(), list(state)]).unwrap()), 17);
            // The failed fetch must leave this terminal transition pending.
            assert!(run(vec![profile(), list("completed")]).is_err());
            let complete = run(vec![profile(), list("completed"), history(6, 31)]).unwrap();
            assert_eq!(total(&complete), 31);
            assert_eq!(total(&run(vec![profile(), list("completed")]).unwrap()), 31);
        }
    }
}

#[test]
fn claude_retries_a_missing_result_before_a_retained_process_reset() {
    let fixture = Fixture::new();
    let path = fixture.path("state/cloud.json");
    let run = |steps| scan(&path, Source::Claude, steps);
    let list = |sequence| {
        (
            LIST,
            200,
            json!({"data":[{"id":"work","last_event_sequence_num":sequence}]}).to_string(),
        )
    };
    let result = |sequence, input| {
        json!({"sequence_num":sequence,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}})
    };
    let history = |data| {
        (
            "/v1/code/sessions/work/events?limit=500",
            200,
            json!({"data":data}).to_string(),
        )
    };
    let tail = json!({"sequence_num":8,"payload":{"type":"system"}});
    let last = result(5, 14);
    let first = history(json!([last, result(4, 17)]));
    assert_eq!(total(&run(vec![profile(), list(5), first]).unwrap()), 31);
    let saved = fs::read(&path).unwrap();
    let mut relabelled = last.clone();
    relabelled["payload"]["modelUsage"] = json!({"other":{"inputTokens":14}});
    for data in [
        json!([tail, last]),
        json!([tail, relabelled]),
        json!([tail, last, result(4, 0)]),
    ] {
        assert!(run(vec![profile(), list(8), history(data)]).is_err());
        assert_eq!(fs::read(&path).unwrap(), saved);
    }
    // A correction from 17 to 11 removes the reset. Both results remain.
    let corrected = history(json!([tail, last, result(4, 11)]));
    assert_eq!(
        total(&run(vec![profile(), list(8), corrected]).unwrap()),
        14
    );
    assert_eq!(total(&run(vec![profile(), list(8)]).unwrap()), 14);
}

#[test]
fn claude_keeps_latest_listing_across_a_failed_refresh() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let run = |steps| scan(&file, Source::Claude, steps);
    let list = |seq| {
        (LIST, 200, json!({"data":[{"id":"work","session_status":"completed","last_event_sequence_num":seq}]}).to_string())
    };
    let history = |seq, input| {
        (EVENTS, 200, json!({"data":[
        {"sequence_num":1,"created_at":1700000000,"payload":{"type":"assistant","message":{"model":"main","id":"private-message","usage":{"input_tokens":input}}}},
        {"sequence_num":seq,"payload":{"type":"system"}}
    ]}).to_string())
    };
    let first = run(vec![profile(), list(6), history(6, 10)]).unwrap();
    assert_eq!(total(&first), 10);
    let saved = fs::read(&file).unwrap();
    assert!(run(vec![profile(), list(9), history(8, 1)]).is_err());

    // Neither an intermediate edit nor an exact hit on the last successful
    // listing can supersede the later revision we have already seen.
    for seq in [7, 6] {
        let err = run(vec![profile(), list(seq)]).err().unwrap();
        assert!(err.to_string().contains("listing"), "{err}");
    }
    let legacy = (
        LIST,
        200,
        json!({"data":[{"id":"work","updated_at":1700000020}]}).to_string(),
    );
    assert!(run(vec![profile(), legacy, history(7, 1)]).is_err());
    assert_eq!(fs::read(&file).unwrap(), saved);
    let repaired = run(vec![profile(), list(9), history(9, 2)]).unwrap();
    assert_eq!(total(&repaired), 2);
    assert_eq!(total(&run(vec![profile(), list(9)]).unwrap()), 2);
    assert!(!file.with_extension("pending").exists());
}

#[test]
fn claude_keeps_latest_listing_even_before_the_first_saved_session() {
    const EVENTS: &str = "/v1/code/sessions/private-work/events?limit=500";
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let run = |steps| scan(&file, Source::Claude, steps);
    let list = |seq| {
        (
            LIST,
            200,
            json!({"data":[{"id":"private-work","last_event_sequence":seq}]}).to_string(),
        )
    };
    assert!(run(vec![profile(), list(9), (EVENTS, 503, String::new())]).is_err());
    assert!(!file.exists());
    let err = run(vec![profile(), list(7)]).err().unwrap();
    assert!(err.to_string().contains("listing"), "{err}");
    let pending = file.with_extension("pending");
    let data = fs::read_to_string(&pending).unwrap();
    for marker in ["private-work", "fake-", "https"] {
        assert!(!data.contains(marker));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&pending).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    state::forget(&file).unwrap();
    assert!(!pending.exists());
    let history = (EVENTS,200,json!({"data":[
        {"sequence_num":7,"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":3}}}}
    ]}).to_string());
    assert_eq!(total(&run(vec![profile(), list(7), history]).unwrap()), 3);
}

#[test]
fn claude_confirms_numbered_edits_with_unnumbered_copies() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    const NEXT: &str = "/v1/code/sessions/work/events?limit=500&cursor=more";
    let list = |n| {
        let session = json!({"id":"work","last_event_sequence_num":n,"session_status":"completed"});
        (LIST, 200, json!({"data":[session]}).to_string())
    };
    let result = |input| {
        json!({"event_id":"same","sequence_num":6,"created_at":1700000000,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}})
    };
    let page = |data: Vec<Value>| (EVENTS, 200, json!({"data":data}).to_string());
    for (paged, copy_first) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = Fixture::new();
        let file = fixture.path("state/cloud.json");
        let run = |steps| scan(&file, Source::Claude, steps);
        let seed = run(vec![profile(), list(6), page(vec![result(10)])]).unwrap();
        assert_eq!(total(&seed), 10);
        assert!(run(vec![profile(), list(12), (EVENTS, 503, String::new())]).is_err());
        // 14 then 16 at the same time is cumulative. A zero between
        // them proves a restart, so the total must instead be 14 + 16.
        for (position, expected) in [(12, 14), (13, 16), (14, 30)] {
            let reset = position == 14;
            let mut numbered = result(if reset { 0 } else { 14 });
            if reset {
                numbered["event_id"] = json!("reset");
                numbered["sequence_num"] = json!(9);
            }
            let mut copy = numbered.clone();
            copy.as_object_mut().unwrap().remove("sequence_num");
            let (one, two) = if copy_first {
                (copy, numbered)
            } else {
                (numbered, copy)
            };
            let mut tail = vec![two];
            if position >= 13 {
                let mut later = result(16);
                later["event_id"] = json!("later");
                later["sequence_num"] = json!(11);
                tail.push(later);
            }
            if reset {
                tail.push(result(14));
            }
            let mut steps = vec![profile(), list(position)];
            let system = json!({"sequence_num":position,"payload":{"type":"system"}});
            let mut data = vec![system, one];
            if paged {
                let first = json!({"data":data,"next_cursor":"more"});
                steps.push((EVENTS, 200, first.to_string()));
                steps.push((NEXT, 200, json!({"data":tail}).to_string()));
            } else {
                data.extend(tail);
                steps.push(page(data));
            }
            assert_eq!(total(&run(steps).unwrap()), expected);
            let cached = run(vec![profile(), list(position)]).unwrap();
            assert_eq!(total(&cached), expected);
        }
    }
}

#[test]
fn claude_retry_can_relabel_each_result_only_once() {
    let prior = serde_json::from_value(json!({
        "source":Source::Claude,"rows":[],"result_sequences":{"first":[6],"second":[6]}
    }))
    .unwrap();
    let accepts = |models| {
        let events = serde_json::from_value(json!([{
            "sequence_num":6,"created_at":1700000000,
            "payload":{"type":"result","modelUsage":models}
        }]))
        .unwrap();
        claude::checked_replay(events, Some(&prior), true, |_| 0).is_some()
    };
    assert!(!accepts(json!({"new":{"inputTokens":8}})));
    assert!(accepts(
        json!({"new":{"inputTokens":8},"other":{"inputTokens":5}})
    ));
    assert!(accepts(
        json!({"new":{"inputTokens":8},"first":{"inputTokens":0}})
    ));
}

#[test]
fn claude_retries_growth_beyond_a_repeated_usage_position() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    let list = |n| {
        let session = json!({"id":"work","last_event_sequence_num":n,"session_status":"completed"});
        (LIST, 200, json!({"data":[session]}).to_string())
    };
    let result = |n, input| {
        json!({"sequence_num":n,"created_at":1700000000+input,
        "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}})
    };
    let events = |data: Vec<Value>| (EVENTS, 200, json!({"data":data}).to_string());
    let fixture = Fixture::new();
    let file = fixture.path("state/cloud.json");
    let run = |steps| scan(&file, Source::Claude, steps);
    let old = result(Some(6), 10);
    let system = json!({"sequence_num":12,"payload":{"type":"system"}});
    let seed = run(vec![profile(), list(6), events(vec![old.clone()])]).unwrap();
    assert_eq!(total(&seed), 10);
    let saved = fs::read(&file).unwrap();
    assert!(run(vec![profile(), list(12), (EVENTS, 503, String::new())]).is_err());
    let mixed = events(vec![old.clone(), result(None, 16), system.clone()]);
    assert!(run(vec![profile(), list(12), mixed]).is_err());
    assert_eq!(fs::read(&file).unwrap(), saved);
    let helper = json!({"sequence_num":10,"created_at":1700000020,
        "payload":{"type":"assistant","message":{"id":"aux","model":"helper","usage":{"input_tokens":3}}}});
    for partial in [
        vec![
            helper.clone(),
            old.clone(),
            result(None, 16),
            system.clone(),
        ],
        vec![helper.clone(), system.clone()],
        vec![helper.clone(), result(None, 0), system.clone()],
        vec![
            helper,
            json!({"sequence_num":6,"created_at":1700000000,
                "payload":{"type":"result","modelUsage":{"main":{}}}}),
            system.clone(),
        ],
    ] {
        assert!(run(vec![profile(), list(12), events(partial)]).is_err());
        assert_eq!(fs::read(&file).unwrap(), saved);
    }
    let repair = events(vec![old, result(Some(11), 22), system]);
    assert_eq!(total(&run(vec![profile(), list(12), repair]).unwrap()), 22);
    assert_eq!(total(&run(vec![profile(), list(12)]).unwrap()), 22);
}

#[test]
fn claude_unread_listing_needs_numbered_progress_before_caching_a_retry() {
    const EVENTS: &str = "/v1/code/sessions/work/events?limit=500";
    let list = |n| {
        let row = json!({"id":"work","last_event_sequence_num":n,"updated_at":1700000000});
        (LIST, 200, json!({"data":[row]}).to_string())
    };
    let history = |n, input| {
        let result = json!({"sequence_num":n,"created_at":1700000000,
            "payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}});
        (EVENTS, 200, json!({"data":[result]}).to_string())
    };
    for (seed, retry) in [(false, 12), (true, 15)] {
        let fixture = Fixture::new();
        let path = fixture.path("state/cloud.json");
        let run = |steps| scan(&path, Source::Claude, steps);
        if seed {
            let old = run(vec![profile(), list(None), history(None, 14)]).unwrap();
            assert_eq!(total(&old), 14);
        }
        let saved = fs::read(&path).ok();
        assert!(
            run(vec![
                profile(),
                list(Some(12)),
                (EVENTS, 503, String::new())
            ])
            .is_err()
        );
        let current = list(Some(retry));
        let err = run(vec![profile(), current.clone(), history(None, 2)]).err();
        assert!(err.is_some_and(|e| e.to_string().contains("session history")));
        assert_eq!(fs::read(&path).ok(), saved);
        // A numbered system event does not date an unnumbered counter.
        let mixed = json!({"data":[
            {"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":2}}}},
            {"sequence_num":retry,"payload":{"type":"system"}}
        ]});
        let err = run(vec![
            profile(),
            current.clone(),
            (EVENTS, 200, mixed.to_string()),
        ])
        .err();
        assert!(err.is_some_and(|e| e.to_string().contains("session history")));
        assert_eq!(fs::read(&path).ok(), saved);
        let mut partial = mixed;
        partial["data"].as_array_mut().unwrap().push(json!({
            "sequence_num":retry-1,"created_at":1700000001,"payload":{"type":"assistant",
            "message":{"id":"aux","model":"helper","usage":{"input_tokens":1}}}
        }));
        let helper = (EVENTS, 200, partial.to_string());
        assert!(run(vec![profile(), current.clone(), helper]).is_err());
        assert_eq!(fs::read(&path).ok(), saved);
        assert!(path.with_extension("pending").is_file());
        assert!(run(vec![profile(), list(Some(retry - 1))]).is_err());

        let restored = run(vec![profile(), current.clone(), history(Some(retry), 8)]).unwrap();
        assert_eq!(total(&restored), 8);
        assert!(!path.with_extension("pending").exists());
        assert_eq!(total(&run(vec![profile(), current]).unwrap()), 8);
    }
}

#[test]
fn claude_pending_listings_survive_interruption_but_not_a_completed_retry() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let pending = file.with_extension("pending");
    let mut state = State::open(file.clone()).unwrap();
    let key = |state: &State, id| {
        state
            .pending(Source::Claude, "fake-org", id, None)
            .unwrap()
            .0
    };
    let first = key(&state, "one");
    let second = key(&state, "two");
    state
        .remember_listings([(first.as_str(), 5), (second.as_str(), 9)].into_iter())
        .unwrap();
    assert!(state::forget(&file).is_err());
    // Simulate an interruption between the first commit and marker cleanup.
    state
        .commit(
            Source::Claude,
            first.clone(),
            None,
            state::Progress {
                listed_sequence: Some(5),
                ..Default::default()
            },
            Rows::new(),
        )
        .unwrap();
    drop(state);
    fs::write(file.with_extension("tmp"), b"unfinished").unwrap();
    let mut reopened = State::open(file.clone()).unwrap();
    assert_eq!(reopened.unread_sequence(&first), None);
    assert_eq!(reopened.unread_sequence(&second), Some(9));
    assert!(!file.with_extension("tmp").exists());
    reopened
        .remember_listings([(second.as_str(), 7)].into_iter())
        .unwrap();
    drop(reopened);
    assert_eq!(
        State::open(file.clone()).unwrap().unread_sequence(&second),
        Some(9)
    );
    let list = (
        LIST,
        200,
        json!({"data":[{"id":"two","last_event_sequence_num":9}]}).to_string(),
    );
    let history = ("/v1/code/sessions/two/events?limit=500",200,json!({"data":[
        {"sequence_num":9,"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":7}}}}
    ]}).to_string());
    let repaired = scan(&file, Source::Claude, vec![profile(), list, history]).unwrap();
    assert_eq!(total(&repaired), 7);
    assert!(!pending.exists());
}

#[test]
fn claude_remembers_a_gap_without_blocking_other_sessions() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let list = (
        LIST,
        200,
        json!({"data":[
            {"id":"gap","last_event_sequence_num":9},
            {"id":"intact","last_event_sequence_num":3}
        ]})
        .to_string(),
    );
    let history = |n, input| {
        json!({"data":[{"sequence_num":n,"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}]}).to_string()
    };
    assert!(
        scan(
            &file,
            Source::Claude,
            vec![
                profile(),
                list.clone(),
                ("/v1/code/sessions/gap/events?limit=500", 200, history(8, 1)),
                (
                    "/v1/code/sessions/intact/events?limit=500",
                    200,
                    history(3, 12)
                ),
            ]
        )
        .is_err()
    );
    assert_eq!(total(&State::open(file.clone()).unwrap().ledger), 12);
    let repaired = scan(
        &file,
        Source::Claude,
        vec![
            profile(),
            list.clone(),
            (
                "/v1/code/sessions/gap/events?limit=500",
                200,
                history(9, 10),
            ),
        ],
    )
    .unwrap();
    assert_eq!(total(&repaired), 22);
    assert_eq!(
        total(&scan(&file, Source::Claude, vec![profile(), list]).unwrap()),
        22
    );
    assert!(!file.with_extension("pending").exists());
}

#[test]
fn claude_remembers_a_valid_listing_when_the_next_page_fails() {
    let f = Fixture::new();
    let file = f.path("state/cloud.json");
    let run = |steps| scan(&file, Source::Claude, steps);
    let list = |n| {
        (
            LIST,
            200,
            json!({"data":[{"id":"work","last_event_sequence_num":n}]}).to_string(),
        )
    };
    let history = |n, input| {
        ("/v1/code/sessions/work/events?limit=500",200,json!({"data":[
        {"sequence_num":n,"created_at":1700000000,"payload":{"type":"result","modelUsage":{"main":{"inputTokens":input}}}}
    ]}).to_string())
    };
    let first = run(vec![profile(), list(6), history(6, 10)]).unwrap();
    assert_eq!(total(&first), 10);
    let saved = fs::read(&file).unwrap();
    let start = (
        LIST,
        200,
        json!({"data":[{"id":"work","last_event_sequence_num":12}],"next_cursor":"more"})
            .to_string(),
    );
    let error = run(vec![
        profile(),
        start,
        (
            "/v1/code/sessions?limit=100&cursor=more",
            503,
            String::new(),
        ),
    ])
    .err()
    .unwrap();
    assert!(error.to_string().contains("503"));
    assert_eq!(fs::read(&file).unwrap(), saved);
    for earlier in [6, 9] {
        let err = run(vec![profile(), list(earlier)])
            .err()
            .expect("older listing passed after a failed second page");
        assert!(err.to_string().contains("listing"), "{err}");
    }
    assert_eq!(
        total(&run(vec![profile(), list(12), history(12, 14)]).unwrap()),
        14
    );
    assert!(!file.with_extension("pending").exists());
}

#[test]
fn claude_retains_valid_advances_on_either_side_of_a_malformed_row() {
    let valid = json!({"id":"work","last_event_sequence_num":12});
    for items in [json!([{}, valid]), json!([valid, {}])] {
        let f = Fixture::new();
        let file = f.path("state/cloud.json");
        let run = |items: Value| {
            scan(
                &file,
                Source::Claude,
                vec![profile(), (LIST, 200, json!({"data":items}).to_string())],
            )
        };
        let error = run(items).err().unwrap();
        assert!(error.to_string().contains("metadata"), "{error}");
        let error = run(json!([{"id":"work","last_event_sequence_num":8}]))
            .err()
            .unwrap();
        assert!(error.to_string().contains("listing"), "{error}");
        assert!(!file.exists());
    }
}
