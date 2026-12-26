//! Context estimator v2 for provider reads. Reuse the export reader's
//! streaming projection, leaving the export format and its totals alone.
use std::collections::{BTreeMap, HashMap, HashSet};

use turbotokens_adapter_all::cloud::{Counts, RequestTotals};

use super::{ChatGptNodeKind as Kind, RawConversation, RawMapping, normalize_model};

fn window(model: &str) -> u64 {
    if model.contains("instant") {
        54_000
    } else if model.contains("pro") {
        400_000
    } else {
        256_000
    }
}

fn call(window: u64, context: u64, previous: u64) -> Counts {
    let summary = window / 10;
    let seen = if context <= window {
        context
    } else {
        summary + (context - window) % (window - summary)
    };
    let input = seen.min(context.saturating_sub(previous));
    Counts {
        input,
        cache_read: seen - input,
        ..Counts::default()
    }
}

#[derive(Clone, Copy, Default)]
struct Branch<'a> {
    size: u64,
    previous: u64,
    awaiting_reply: bool,
    call_context: u64,
    call_output: u64,
    model: Option<&'a str>,
}

pub(crate) fn chatgpt(bytes: &[u8]) -> Option<BTreeMap<(String, String), RequestTotals>> {
    let chat: RawConversation = serde_json::from_slice(bytes).ok()?;
    let RawMapping::ChatGpt(nodes) = chat.mapping? else {
        return None;
    };
    let fallback = chat.create_time.or(chat.update_time);
    let default_model = chat.default_model_slug.or(chat.model);
    let mut rows = BTreeMap::<_, RequestTotals>::new();
    let mut branches = HashMap::<&str, Branch>::with_capacity(nodes.len());

    // Mapping order is arbitrary. Unwind each unvisited path iteratively so
    // very long chats need neither recursion nor a walk per ancestor per turn.
    for id in nodes.keys() {
        let mut path = Vec::new();
        let mut visiting = HashSet::new();
        let mut cursor = Some(id.as_str());
        let mut branch = Branch::default();
        while let Some(key) = cursor {
            if let Some(parent) = branches.get(key) {
                branch = *parent;
                break;
            }
            let node = nodes.get(key)?;
            if node.incomplete_reply || !visiting.insert(key) {
                return None;
            }
            path.push((key, node));
            cursor = node.parent.as_deref();
        }
        for (key, node) in path.into_iter().rev() {
            let tokens = if node.kind == Kind::Ignored {
                node.context_tokens
            } else {
                node.ancestor_contribution()
            };
            if tokens > 0 && node.prompt {
                branch.awaiting_reply = true;
                branch.model = None;
            } else if tokens > 0
                && matches!(node.kind, Kind::AssistantReply | Kind::AssistantThoughts)
            {
                // Thoughts, code and prose can be fragments of one answer.
                // Only the first piece after user or tool content reads input.
                branch.model = node.model.as_deref().or(branch.model);
                let model = normalize_model(branch.model.or(default_model.as_deref()));
                let mut counts = Counts::default();
                if branch.awaiting_reply {
                    counts = call(window(&model), branch.size, branch.previous);
                    branch.previous = branch.size;
                    branch.awaiting_reply = false;
                    branch.call_context = counts.input + counts.cache_read;
                    branch.call_output = 0;
                }
                counts.output = tokens;
                if let Some(day) = node.day.as_ref().or(fallback.as_ref()) {
                    rows.entry((day.clone(), model.clone()))
                        .or_default()
                        .record(&model, counts, branch.call_context, branch.call_output);
                }
                branch.call_output += tokens;
            }
            branch.size += tokens;
            branches.insert(key, branch);
        }
    }
    Some(rows)
}

#[cfg(test)]
#[test]
fn shared_estimator_vectors() {
    #[derive(serde::Deserialize)]
    struct Node {
        parent: isize,
        role: String,
        size: usize,
        kind: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        nodes: Option<Vec<Node>>,
        name: String,
        app: String,
        model: String,
        window: u64,
        calls: Vec<u64>,
        parents: Option<Vec<isize>>,
        output: u64,
        expected: Counts,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../../tests/fixtures/estimator-v2.json")).unwrap();
    assert!(cases.iter().any(|case| case.nodes.is_some()));
    for case in cases {
        if case.app == "chatgpt" {
            assert_eq!(window(&case.model), case.window);
        }
        let mut counts = Counts {
            output: case.output,
            ..Counts::default()
        };
        let mut reads = Vec::new();
        for (i, &context) in case.calls.iter().enumerate() {
            let parent = case.parents.as_ref().map_or(i as isize - 1, |p| p[i]);
            let previous = case.calls.get(parent as usize).copied().unwrap_or(0);
            let usage = call(case.window, context, previous);
            reads.push((usage.input, usage.cache_read));
            counts += usage;
        }
        assert_eq!(counts, case.expected, "{}", case.name);

        if let Some(nodes) = case.nodes {
            use serde_json::json;
            let mut mapping = serde_json::Map::new();
            for (i, n) in nodes.iter().enumerate() {
                let text = "abcd".repeat(n.size);
                let content = match n.kind.as_deref() {
                    Some("thoughts") => {
                        json!({"content_type":"thoughts","thoughts":[{"content":text}]})
                    }
                    Some("code") => json!({"content_type":"code","text":text}),
                    _ => json!({"content_type":"text","parts":[text]}),
                };
                let hidden = n.role == "hidden";
                // Give every piece its own UTC day so aggregation cannot
                // hide extra calls or a read on the wrong branch.
                mapping.insert(
                    i.to_string(),
                    json!({
                        "parent": (n.parent >= 0).then(||n.parent.to_string()),
                        "message": {
                            "create_time": 1700000000 + i * 86400,
                            "author":{"role": if hidden {"assistant"} else {&n.role}},
                            "metadata":{"is_hidden":hidden}, "content":content
                        }
                    }),
                );
            }
            let tree = json!({"default_model_slug":case.model, "create_time":1700000000, "mapping":mapping});
            let rows = chatgpt(tree.to_string().as_bytes()).unwrap();
            let mut actual = Counts::default();
            let mut actual_reads = Vec::new();
            for row in rows.into_values().map(|usage| usage.counts) {
                if row.input > 0 || row.cache_read > 0 {
                    actual_reads.push((row.input, row.cache_read));
                }
                actual += row;
            }
            assert_eq!(actual_reads, reads, "{}", case.name);
            assert_eq!(actual, case.expected, "{}", case.name);
        }
    }
}
