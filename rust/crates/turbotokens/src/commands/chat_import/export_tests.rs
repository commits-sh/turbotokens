//! Exercise the real streaming importers, not only the per-call arithmetic.
use super::*;
use serde_json::json;

const AT: &str = "2026-01-05T12:00:00Z";

fn current(value: Value) -> Vec<ChatLedgerRow> {
    let bytes = serde_json::to_vec(&value).unwrap();
    parse_export_reader(bytes.as_slice(), true).unwrap()
}

fn check(row: &ChatLedgerRow, input: u64, cache: u64, output: u64) {
    assert_eq!(row.input, input);
    assert_eq!(row.output, output);
    assert_eq!(
        row.estimate,
        Some(Estimate {
            rule: 2,
            cache_read: cache
        })
    );
}

#[test]
fn exported_conversations_match_shared_tree_cases() {
    let fixtures: Vec<Value> =
        serde_json::from_str(include_str!("../../../tests/fixtures/estimator-v2.json")).unwrap();
    let mut covered = HashSet::new();
    for case in fixtures {
        let Some(nodes) = case["nodes"].as_array() else {
            continue;
        };
        let app = case["app"].as_str().unwrap();
        if !matches!(app, "chatgpt" | "deepseek" | "grok" | "claude") {
            continue;
        }
        covered.insert(app.to_owned());
        let model = &case["model"];
        let mut mapping = serde_json::Map::new();
        let mut messages = Vec::new();
        let mut responses = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            let id = index.to_string();
            let p = node["parent"].as_i64().unwrap();
            let parent = (p >= 0).then(|| p.to_string());
            let text = "abcd".repeat(node["size"].as_u64().unwrap() as usize);
            let role = node["role"].as_str().unwrap();
            match app {
                "claude" => messages.push(
                    json!({"uuid":id,"sender":if role=="user" {"human"} else {role},
                    "parent_message_uuid":parent,"created_at":AT,"text":text}),
                ),
                "grok" => responses.push(json!({"response":{"_id":id,"parent_response_id":parent,
                    "sender":role,"model":model,"create_time":AT,"message":text}})),
                "deepseek" => {
                    let kind = match (role, node["kind"].as_str()) {
                        ("assistant", Some("thoughts")) => "THINK",
                        ("assistant", _) => "RESPONSE",
                        _ => "REQUEST",
                    };
                    mapping.insert(id,json!({"parent":parent,"message":{"model":model,"inserted_at":AT,"role":role,
                        "fragments":[{"type":kind,"content":text}]}}));
                }
                _ => {
                    let hidden = role == "hidden";
                    let content = match node["kind"].as_str() {
                        Some("thoughts") => {
                            json!({"content_type":"thoughts","thoughts":[{"content":text}]})
                        }
                        Some("code") => json!({"content_type":"code","text":text}),
                        _ => json!({"content_type":"text","parts":[text]}),
                    };
                    mapping.insert(id,json!({"parent":parent,"message":{"create_time":1700000000,
                        "author":{"role":if hidden {"assistant"} else {role}}, "metadata":{"is_hidden":hidden},"content":content}}));
                }
            }
        }
        let export = match app {
            "claude" => json!([{"model":model,"chat_messages":messages}]),
            "grok" => json!({"conversations":[{"responses":responses}]}),
            _ => json!([{"default_model_slug":model,"mapping":mapping}]),
        };
        let rows = current(export);
        assert_eq!(rows.len(), 1, "{}", case["name"]);
        let row = &rows[0];
        assert_eq!(row.app, app);
        assert_eq!(row.model, model.as_str().unwrap());
        assert_eq!(row.conversations, 1);
        let expected = &case["expected"];
        check(
            row,
            expected["input"].as_u64().unwrap(),
            expected["cache_read"].as_u64().unwrap(),
            expected["output"].as_u64().unwrap(),
        );
        if case["name"] == "one-answer-in-three-pieces" {
            assert_eq!(row.messages, 1);
        }
    }
    assert_eq!(covered.len(), 4);
}

#[test]
fn chatgpt_account_counts_use_the_same_message_boundaries_as_the_mac_and_browser() {
    let prompt =
        json!({"author":{"role":"user"},"content":{"content_type":"text","parts":["abcd"]}});
    let reply =
        json!({"author":{"role":"assistant"},"content":{"content_type":"text","parts":["abcd"]}});
    let mut memory = reply.clone();
    memory["recipient"] = json!("bio");
    let mut named = reply.clone();
    named["author"]["name"] = json!("bio");
    let mut hidden = memory.clone();
    hidden["metadata"] = json!({"is_hidden":true,"attachments":[{"extracted_content":"abcd"}]});
    let mut system = hidden.clone();
    system["author"]["role"] = json!("system");
    system["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("is_hidden");

    let tool = |content: Value| json!({"author":{"role":"tool"},"content":content});
    let ui = tool(json!({"content_type":"sonic_webpage","text":"abcd"}));
    let quote =
        tool(json!({"content_type":"tether_quote","text":"abcd","result":"abcd","summary":"abcd"}));
    let execution = tool(json!({"content_type":"execution_output","text":"abcd","result":"abcd"}));
    let mut mirror = reply.clone();
    mirror["content"]["text"] = json!("abcd");
    mirror["content"]["result"] = json!("abcd");
    let mut stopped = reply.clone();
    stopped["content"] = json!({"content_type":"thoughts","thoughts":[],"text":"abcd"});

    // Matching the total alone is insufficient. Each column is merged by maximum.
    for (middle, input, cache, output, calls) in [
        (vec![memory], 1, 0, 2, 1),
        (vec![named], 1, 0, 2, 1),
        (vec![hidden], 2, 0, 1, 1),
        (vec![system], 2, 0, 1, 1),
        (vec![reply.clone(), ui], 1, 0, 2, 1),
        (vec![reply.clone(), quote], 5, 1, 2, 2),
        (vec![reply.clone(), execution], 3, 1, 2, 2),
        (vec![mirror], 1, 0, 2, 1),
        (vec![stopped], 1, 0, 1, 1),
    ] {
        let mut mapping = serde_json::Map::new();
        let mut parent = None;
        for (i, message) in std::iter::once(&prompt)
            .chain(&middle)
            .chain([&reply])
            .enumerate()
        {
            mapping.insert(i.to_string(), json!({"parent":parent,"message":message}));
            parent = Some(i.to_string());
        }
        let detail =
            json!({"mapping":mapping,"create_time":1700000000,"default_model_slug":"gpt-5"});
        let provider = estimator::chatgpt(detail.to_string().as_bytes()).unwrap();
        assert_eq!(provider.len(), 1);
        let counts = provider.values().next().unwrap().counts;
        assert_eq!(
            (counts.input, counts.cache_read, counts.output),
            (input, cache, output)
        );
        let rows = current(json!([detail]));
        assert_eq!(rows.len(), 1);
        check(&rows[0], input, cache, output);
        assert_eq!(rows[0].messages, calls);
    }
}

#[test]
fn chatgpt_account_images_match_across_parts_and_attachments() {
    let attached = json!({"name":"diagram.png","file_id":"sample"});
    for (part, file, expected) in [
        (
            json!({"content_type":"image","asset_pointer":"sample","file_id":"other"}),
            json!({"type":"image","fileId":"sample"}),
            1000,
        ),
        (
            json!({"content_type":"image","file_id":"sample","file_uuid":"other"}),
            attached.clone(),
            1000,
        ),
        (
            json!({"content_type":"image","source":{"documentId":"sample"},"file_id":"other"}),
            attached.clone(),
            1000,
        ),
        (
            json!({"content_type":"image","content_hash":"sample"}),
            attached.clone(),
            2000,
        ),
        (
            json!({"type":"image","file_hash":"sample"}),
            json!({"type":"image","source":{"checksum":"sample"}}),
            1000,
        ),
        (
            json!({"type":"image","fileMetadataId":"sample"}),
            json!({"type":"image","asset_pointer":"sediment://sample"}),
            1000,
        ),
        (
            json!({"content_type":"image","asset_pointer":"sample"}),
            attached.clone(),
            1000,
        ),
        (json!({"asset_pointer":"sample"}), attached, 1000),
        (json!("abcd"), json!({"type":"image"}), 1001),
        (json!("abcd"), json!({"name":"drawing.svg"}), 1001),
        (json!("abcd"), json!({"name":"drawing.tiff"}), 1),
        (
            json!("abcd"),
            json!({"file_type":"image/jpeg","mime_type":"text/plain"}),
            1,
        ),
        (
            json!("abcd"),
            json!({"name":"note.png","text":"abcdefgh"}),
            3,
        ),
        (
            json!("abcd"),
            json!({"extracted_content":"","text":"abcdefgh"}),
            3,
        ),
        (
            json!("abcd"),
            json!({"type":"image","extracted_content":"abcd","text":"abcdefgh"}),
            2,
        ),
    ] {
        let rows = current(json!([{"create_time":1700000000,"mapping":{
            "a":{"message":{"author":{"role":"human"},"content":{"parts":["abcd"]}}},
            "b":{"parent":"a","message":{"author":{"role":"assistant"},
               "content":{"content_type":"code","parts":[]}}},
            "c":{"parent":"b","message":{"author":{"role":"assistant"},
               "content":{"content_type":"text","parts":[part]},"metadata":{"attachments":[file]}}}
        }}]));
        assert_eq!(rows[0].messages, 1);
        check(&rows[0], 1, 0, expected);
    }
}

#[test]
fn unreadable_chatgpt_parts_cannot_be_masked_by_an_older_reply_or_text_mirror() {
    for parts in [
        json!([null]),
        json!([{}]),
        json!([{"content":"abcd"}]),
        json!([{"type":"input_image"}]),
    ] {
        let detail = json!({"create_time":1700000000,"mapping":{
          "a":{"message":{"author":{"role":"user"},"content":{"parts":["abcd"]}}},
          "b":{"parent":"a","message":{"author":{"role":"assistant"},
            "content":{"content_type":"text","parts":["abcd"]}}},
          "c":{"parent":"b","message":{"author":{"role":"assistant"},
            "content":{"content_type":"text","parts":parts,"text":"abcd"}}}
        }});
        assert!(estimator::chatgpt(detail.to_string().as_bytes()).is_none());
        let bytes = serde_json::to_vec(&json!([detail])).unwrap();
        assert!(parse_export_reader(bytes.as_slice(), true).is_err());
        assert!(parse_export_reader(bytes.as_slice(), false).is_ok());
    }
}

#[test]
fn account_estimates_include_visible_assistant_files_and_images() {
    let note = json!({"name":"notes.txt","extracted_content":"abcd".repeat(4)});
    let image =
        json!({"content_type":"image_asset_pointer","asset_pointer":"file-service://file-example"});
    for (parts, attachments, input, output, messages) in [
        (json!(["abcd"]), json!([note]), 7, 6, 2),
        (json!([image]), json!([]), 1002, 1001, 2),
        (json!([""]), json!([note]), 6, 5, 2),
    ] {
        let export = json!([{"create_time":1700000000,"mapping":{
            "a":{"message":{"author":{"role":"user"},"content":{"content_type":"text","parts":["abcd"]}}},
            "b":{"parent":"a","message":{"author":{"role":"assistant"},
                "content":{"content_type":"multimodal_text","parts":parts},"metadata":{"attachments":attachments}}},
            "c":{"parent":"b","message":{"author":{"role":"user"},"content":{"content_type":"text","parts":["abcd"]}}},
            "d":{"parent":"c","message":{"author":{"role":"assistant"},"content":{"content_type":"text","parts":["abcd"]}}}
        }}]);
        let rows = current(export);
        assert_eq!(rows[0].messages, messages);
        check(&rows[0], input, messages - 1, output);
    }
    let claude = current(json!([{"created_at":AT,"chat_messages":[
        {"sender":"human","text":"abcd"},
        {"sender":"assistant","text":"","attachments":[note]},
        {"sender":"human","text":"abcd"},
        {"sender":"assistant","text":"abcd"}
    ]}]));
    assert_eq!(claude[0].messages, 2);
    check(&claude[0], 6, 1, 5);
}

#[test]
fn tool_media_adds_context_without_inflating_reply_output() {
    let image =
        json!({"type":"image","source":{"type":"url","url":"https://example.invalid/a.png"}});
    let data = json!([{"created_at":AT,"chat_messages":[
        {"sender":"human","text":"abcd"},
        {"sender":"assistant","content":[
            {"type":"text","text":"abcd"},
            {"type":"tool_result","content":[image]},
            {"type":"text","text":"abcd"}
        ]}
    ]}]);
    let rows = current(data);
    check(&rows[0], 1002, 1, 2);
    let summary = format_human_summary(&rows, &SkippedRows::default(), 0);
    assert!(summary.contains("cached:   ≈ 1 token\n"));
    assert!(summary.contains("output:   ≈ 2 tokens\n"));
    let tool_only = json!([{"created_at":AT,"chat_messages":[
        {"sender":"human","text":"abcd"},
        {"sender":"assistant","content":[{"type":"tool_result","content":[image]}]},
        {"sender":"assistant","text":"abcd"}
    ]}]);
    let rows = current(tool_only);
    check(&rows[0], 1001, 0, 1);
    assert_eq!(rows[0].messages, 1);
}

#[test]
fn file_text_is_part_of_visible_deepseek_and_grok_replies() {
    let file = json!({"name":"notes.txt","extracted_content":"abcd".repeat(4)});
    let deepseek = json!([{"inserted_at":AT,"mapping":{
        "a":{"message":{"role":"user","fragments":[{"type":"REQUEST","content":"abcd"}]}},
        "b":{"parent":"a","message":{"role":"assistant","files":[file],
          "fragments":[{"type":"RESPONSE","content":"abcd"}]}}
    }}]);
    let grok = json!({"create_time":AT,"responses":[
        {"response":{"sender":"user","message":"abcd"}},
        {"response":{"sender":"assistant","message":"abcd","attachments":[file]}}]});
    for data in [deepseek, grok] {
        let legacy =
            parse_export_reader(serde_json::to_vec(&data).unwrap().as_slice(), false).unwrap();
        assert_eq!(legacy[0].output, 1);
        check(&current(data)[0], 1, 0, 5);
    }
}

#[test]
fn grok_accepts_response_aliases_and_mirrored_step_results() {
    let calls = json!([{"id":"a","name":"find"},{"id":"b","function":{"name":"open","arguments":"abcdefgh"}}]);
    let results =
        json!([{"toolCallId":"a","output":"data"},{"toolCallId":"b","output":"12345678"}]);
    let steps = json!([{"toolUsageResults":[results[0]]},{"toolUsageResults":[results[1]]}]);
    for key in [
        "toolResponses",
        "tool_responses",
        "toolResults",
        "tool_results",
        "steps",
    ] {
        let mut reply =
            json!({"sender":"assistant","message":"done","tool_calls":calls,"steps":steps});
        if key != "steps" {
            reply[key] = results.clone();
        }
        let conversation = json!({"model":"grok-4","createTime":AT,"responses":[
            {"sender":"human","message":"user"},reply,
            {"sender":"human","message":"followup"},{"sender":"assistant","message":"last"}
        ]});
        for data in [
            conversation.clone(),
            json!({"conversations":[conversation]}),
        ] {
            let rows = current(data);
            assert_eq!(rows.len(), 1);
            check(&rows[0], 11, 12, 6);
            assert_eq!(rows[0].model, "grok-4");
        }
    }
}

#[test]
fn partial_or_repeated_grok_results_share_one_prefix_per_call() {
    let a = json!({"toolCallId":"a","output":"data"});
    let b = json!({"toolCallId":"b","output":"12345678"});
    for (top, steps) in [
        (json!([a]), json!([a, b])),
        (json!([b]), json!([a])),
        (json!([]), json!([a, b])),
        (json!([]), json!([a, a, b])),
    ] {
        let data = json!({"model":"grok-4","createTime":AT,"responses":[
            {"sender":"human","message":"user"},
            {"sender":"assistant","message":"done",
                "tool_calls":[{"id":"a","name":"find"},{"id":"b","function":{"name":"open","arguments":"abcdefgh"}}],
                "tool_responses":top, "steps":[{"toolUsageResults":steps}]},
            {"sender":"human","message":"followup"},{"sender":"assistant","message":"last"}
        ]});
        check(&current(data)[0], 11, 12, 6);
    }
}

#[test]
fn grok_reads_tool_result_aliases_once_and_carries_them_into_later_turns() {
    let mut export = json!({"create_time":AT,"responses":[
        {"response":{"sender":"user","message":"abcd"}},
        {"response":{"sender":"assistant","message":"abcd","toolCalls":["abcd"],
            "toolResults":[{"text":"abcdabcd"}]}},
        {"response":{"sender":"user","message":"abcd"}},
        {"response":{"sender":"assistant","message":"abcd"}}
    ]});
    // The camelCase spelling was ignored by the original offline format.
    let legacy =
        parse_export_reader(serde_json::to_vec(&export).unwrap().as_slice(), false).unwrap();
    assert_eq!(legacy[0].input, 5);
    check(&current(export.clone())[0], 6, 5, 3); // reads of 1, 4, 6
    let reply = &mut export["responses"][1]["response"];
    reply["tool_results"] = reply["toolResults"].clone();
    check(&current(export)[0], 6, 5, 3);
}

#[test]
fn embedded_steps_use_distinct_prefixes_and_do_not_bill_tool_output() {
    let text = |n| "abcd".repeat(n);
    let claude = json!([{"created_at":AT,"chat_messages":[
        {"sender":"human","text":text(3)},{"sender":"assistant","content":[
            {"type":"text","text":text(2)},{"type":"tool_result","content":text(4)},
            {"type":"text","text":text(3)},{"type":"tool_result","content":text(1)},
            {"type":"text","text":text(1)}]}]}]);
    let deepseek = json!([{"inserted_at":AT,"mapping":{
        "a":{"message":{"role":"user","fragments":[{"type":"REQUEST","content":text(3)}]}},
        "b":{"parent":"a","message":{"role":"assistant","fragments":[
           {"type":"THINK","content":text(2)},{"type":"SEARCH","content":text(4)},
           {"type":"RESPONSE","content":text(3)},{"type":"SEARCH","content":text(1)},
           {"type":"RESPONSE","content":text(1)}]}}
    }}]);
    let grok = json!({"create_time":AT,"responses":[
        {"response":{"sender":"user","message":text(3)}},
        {"response":{"sender":"assistant","message":text(1),
          "tool_calls":[text(2),text(3)],"tool_results":[text(4),text(1)]}}]});
    for value in [claude, deepseek, grok] {
        let rows = current(value);
        assert_eq!(rows.len(), 1);
        check(&rows[0], 13, 12, 6); // contexts 3, 9 and 13
        assert_eq!(rows[0].messages, 1);
        let summary = format_human_summary(&rows, &SkippedRows::default(), 0);
        assert!(summary.contains("cached:   ≈ 12 tokens"));
        assert!(summary.contains("1 (1 row)"));
    }
}

#[test]
fn incomplete_or_cyclic_mapping_cannot_publish_a_partial_recount() {
    for parent in ["missing", "self"] {
        let value = json!([{"mapping":{"self":{"parent":parent,"message":{
            "author":{"role":"assistant"},"create_time":1700000000,
            "content":{"content_type":"text","parts":["private-example"]}}}}}]);
        let bytes = serde_json::to_vec(&value).unwrap();
        let err = parse_export_reader(bytes.as_slice(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("incomplete or cyclic"), "{err}");
        assert!(!err.contains("private-example"));
        assert!(parse_export_reader(bytes.as_slice(), false).is_ok());
    }
}

#[test]
fn current_row_retention_and_cache_cap_are_independent_of_legacy_preview() {
    let row = |day: &str| ChatLedgerRow {
        day: day.into(),
        app: "claude".into(),
        model: "unknown".into(),
        estimate: Some(Estimate {
            rule: 2,
            cache_read: MAX_ROW_CACHE_READ + 1,
        }),
        input: 0,
        output: 1,
        messages: 100_000,
        conversations: 1,
    };
    let rows = [
        row("2025-11-20"),
        row("2025-11-21"),
        row("2026-12-27"),
        row("2026-12-28"),
    ];
    let (payload, skipped, clamped) =
        prepare_windowed_payload(true, &rows, parse_iso_day("2026-12-26").unwrap());
    assert_eq!(payload.v, 2);
    let (empty, _, _) = prepare_windowed_payload(true, &[], 0);
    assert_eq!(empty.v, 2);
    assert_eq!(skipped.total(), 2);
    assert_eq!(clamped, 2);
    assert_eq!(payload.rows.len(), 2);
    assert_eq!(payload.rows[0].day, "2025-11-21");
    assert_eq!(payload.rows[1].day, "2026-12-27");
    check(&payload.rows[0], 0, MAX_ROW_CACHE_READ, 1);
}
