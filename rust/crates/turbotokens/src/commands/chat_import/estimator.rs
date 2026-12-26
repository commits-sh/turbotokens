//! The provider reader and current exports walk the same projected conversation.
//! A branch remembers the start of its last call, not the length of its reply.
use std::collections::{BTreeMap, HashMap};

use turbotokens_adapter_all::cloud::{Counts, RequestTotals};

use super::{
    ChatGptNode, ChatGptNodeKind as Kind, DeepSeekNodeKind, GrokNode, GrokNodeKind,
    RawConversation, RawMapping, RowAcc, Value, claude_parents, estimate_nested_text_tokens,
    normalize_model,
};

fn window(app: &str, model: &str) -> u64 {
    match app {
        "chatgpt" if model.contains("instant") => 54_000,
        "chatgpt" if model.contains("pro") => 400_000,
        "chatgpt" | "grok" => 256_000,
        "gemini" => 1_000_000,
        "claude" => claude_window(model),
        _ => 128_000,
    }
}

fn claude_window(model: &str) -> u64 {
    // A full release date is not a minor version.
    let mut parts = model.split(['-', '.', '_', ':']).peekable();
    while let Some(part) = parts.next() {
        let family = part.trim_end_matches(|ch: char| ch.is_ascii_digit());
        if !matches!(family, "fable" | "opus" | "sonnet" | "haiku") {
            continue;
        }
        let number = |s: &str| (s.len() <= 2).then(|| s.parse::<u8>().ok()).flatten();
        let major = if part == family {
            parts.next_if(|s| number(s).is_some()).and_then(number)
        } else {
            number(&part[family.len()..])
        };
        let Some(major) = major else {
            continue;
        };
        let minor = parts.peek().and_then(|s| number(s)).unwrap_or(0);
        return match (family, major, minor) {
            ("opus" | "sonnet", 5.., _)
            | ("fable", 6.., _)
            | ("fable", 5, 1..)
            | ("haiku", 5, 5) => 1_000_000,
            ("opus", 4, 6..=8) | ("sonnet", 4, 6) | ("fable", 5, 0) => 500_000,
            _ => 200_000,
        };
    }
    200_000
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

#[derive(Clone, Copy, Default, PartialEq)]
enum Speaker {
    #[default]
    Context,
    Prompt,
    Assistant,
}

#[derive(Clone, Copy, Default)]
struct Branch<'a> {
    size: u64,
    previous: u64,
    speaker: Speaker,
    call_context: u64,
    call_output: u64,
    model: Option<&'a str>,
}

struct Turn<'a> {
    parent: Option<usize>,
    speaker: Speaker,
    day: Option<&'a str>,
    model: Option<&'a str>,
    size: u64,
    output: u64,
    steps: &'a [u64],
}

struct Piece<'a> {
    day: &'a str,
    model: String,
    counts: Counts,
    message: bool,
    call_context: u64,
    call_output: u64,
}

fn walk(
    app: &str,
    default: Option<&str>,
    turns: &[Turn<'_>],
    mut emit: impl FnMut(Piece<'_>),
) -> Option<()> {
    let mut cache = vec![None; turns.len()];
    let mut visiting = vec![false; turns.len()];
    let mut path = Vec::new();
    // Parent links can point forward. Resolve each node once without recursion.
    for start in 0..turns.len() {
        let mut cursor = Some(start);
        let mut branch = Branch::default();
        while let Some(i) = cursor {
            if let Some(parent) = cache[i] {
                branch = parent;
                break;
            }
            if visiting[i] {
                return None;
            }
            visiting[i] = true;
            path.push(i);
            cursor = turns[i].parent;
        }
        while let Some(i) = path.pop() {
            let turn = &turns[i];
            if turn.size > 0 && turn.speaker == Speaker::Prompt {
                branch.speaker = Speaker::Prompt;
                branch.model = None;
            } else if (turn.size > 0 || !turn.steps.is_empty())
                && turn.speaker == Speaker::Assistant
            {
                branch.model = turn.model.or(branch.model);
                let model = normalize_model(branch.model.or(default));
                let capacity = window(app, &model);
                let mut counts = Counts::default();
                let first = (branch.speaker == Speaker::Prompt).then_some(0);
                for offset in first.into_iter().chain(turn.steps.iter().copied()) {
                    let context = branch.size.saturating_add(offset);
                    let read = call(capacity, context, branch.previous);
                    branch.previous = context;
                    branch.call_context = read.input + read.cache_read;
                    branch.call_output = 0;
                    counts += read;
                }
                counts.output = turn.output;
                if let Some(day) = turn.day {
                    emit(Piece {
                        day,
                        model,
                        counts,
                        message: branch.speaker != Speaker::Assistant || !turn.steps.is_empty(),
                        call_context: branch.call_context,
                        call_output: branch.call_output,
                    });
                }
                branch.speaker = Speaker::Assistant;
                branch.call_output = branch.call_output.saturating_add(turn.output);
            }
            branch.size = branch.size.saturating_add(turn.size);
            cache[i] = Some(branch);
        }
    }
    Some(())
}

fn chatgpt_pieces(
    nodes: &BTreeMap<String, ChatGptNode>,
    default: Option<&str>,
    fallback: Option<&str>,
    emit: impl FnMut(Piece<'_>),
) -> Option<()> {
    let indices: HashMap<_, _> = nodes
        .keys()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut turns = Vec::with_capacity(nodes.len());
    for node in nodes.values() {
        if node.incomplete_reply {
            return None;
        }
        let parent = match node.parent.as_deref() {
            Some(key) => Some(*indices.get(key)?),
            None => None,
        };
        let size = if node.kind == Kind::Ignored {
            node.context_tokens
        } else {
            node.ancestor_contribution()
        };
        turns.push(Turn {
            parent,
            speaker: if node.prompt {
                Speaker::Prompt
            } else if matches!(
                node.kind,
                Kind::AssistantReply | Kind::AssistantThoughts | Kind::AssistantAttachment
            ) {
                Speaker::Assistant
            } else {
                Speaker::Context
            },
            day: node.day.as_deref().or(fallback),
            model: node.model.as_deref(),
            size,
            // Account readers count the full visible reply, including its media.
            output: size,
            steps: &[],
        });
    }
    walk("chatgpt", default, &turns, emit)
}

pub(crate) fn chatgpt(bytes: &[u8]) -> Option<BTreeMap<(String, String), RequestTotals>> {
    let chat: RawConversation = serde_json::from_slice(bytes).ok()?;
    let RawMapping::ChatGpt(nodes) = chat.mapping? else {
        return None;
    };
    let fallback = chat.create_time.or(chat.update_time);
    let default_model = chat.default_model_slug.or(chat.model);
    let mut rows = BTreeMap::<_, RequestTotals>::new();
    chatgpt_pieces(&nodes, default_model.as_deref(), fallback.as_deref(), |p| {
        rows.entry((p.day.to_owned(), p.model.clone()))
            .or_default()
            .record(&p.model, p.counts, p.call_context, p.call_output);
    })?;
    Some(rows)
}

type Buckets = BTreeMap<(String, &'static str, String), RowAcc>;
pub(super) const INCOMPLETE: &str = "incomplete or cyclic conversation in export";

fn aggregate(app: &'static str, index: usize, buckets: &mut Buckets) -> impl FnMut(Piece<'_>) {
    move |piece| {
        let row = buckets
            .entry((piece.day.to_owned(), app, piece.model))
            .or_default();
        row.input = row.input.saturating_add(piece.counts.input);
        row.output = row.output.saturating_add(piece.counts.output);
        row.cache_read = row.cache_read.saturating_add(piece.counts.cache_read);
        row.messages = row.messages.saturating_add(u64::from(piece.message));
        if row.last_conv_idx != Some(index) {
            row.conversations = row.conversations.saturating_add(1);
            row.last_conv_idx = Some(index);
        }
    }
}

pub(super) fn export(
    conv: RawConversation,
    index: usize,
    buckets: &mut Buckets,
) -> Result<(), &'static str> {
    let default = conv.default_model_slug.as_deref().or(conv.model.as_deref());
    match conv.mapping {
        Some(RawMapping::ChatGpt(nodes)) => {
            let day = conv.create_time.or(conv.update_time);
            chatgpt_pieces(
                &nodes,
                default,
                day.as_deref(),
                aggregate("chatgpt", index, buckets),
            )
        }
        Some(RawMapping::DeepSeek(nodes)) => {
            let day = conv.inserted_at.or(conv.updated_at).or(conv.create_time);
            let ids: HashMap<_, _> = nodes.keys().enumerate().map(|(i, key)| (key, i)).collect();
            let turns: Vec<_> = nodes
                .values()
                .map(|node| Turn {
                    parent: node.parent.as_ref().and_then(|key| ids.get(key).copied()),
                    speaker: match node.kind {
                        DeepSeekNodeKind::Assistant
                            if node.output_tokens == 0 && node.attachment_tokens == 0 =>
                        {
                            Speaker::Prompt
                        }
                        DeepSeekNodeKind::Assistant => Speaker::Assistant,
                        DeepSeekNodeKind::Context => Speaker::Prompt,
                        DeepSeekNodeKind::Ignored => Speaker::Context,
                    },
                    day: node.day.as_deref().or(day.as_deref()),
                    model: node.model.as_deref(),
                    size: if node.kind == DeepSeekNodeKind::Ignored {
                        node.context_tokens
                    } else {
                        node.ancestor_contribution()
                    },
                    output: node.output_tokens.saturating_add(node.attachment_tokens),
                    steps: &node.steps,
                })
                .collect();
            walk(
                "deepseek",
                default,
                &turns,
                aggregate("deepseek", index, buckets),
            )
        }
        None => {
            if let Some(messages) = conv.chat_messages {
                let day = conv.created_at.or(conv.updated_at);
                let parents = claude_parents(&messages);
                let turns: Vec<_> = messages
                    .iter()
                    .zip(parents)
                    .map(|(msg, parent)| Turn {
                        parent,
                        speaker: if msg.is_assistant
                            && (msg.output_tokens > 0 || msg.attachment_tokens > 0)
                        {
                            Speaker::Assistant
                        } else if msg.prompt || (msg.is_assistant && !msg.steps.is_empty()) {
                            Speaker::Prompt
                        } else {
                            Speaker::Context
                        },
                        day: msg.day.as_deref().or(day.as_deref()),
                        model: msg.model.as_deref(),
                        size: if msg.counts_as_ancestor {
                            msg.ancestor_contribution()
                        } else {
                            msg.context_tokens
                        },
                        output: msg.output_tokens.saturating_add(msg.attachment_tokens),
                        steps: &msg.steps,
                    })
                    .collect();
                walk(
                    "claude",
                    default,
                    &turns,
                    aggregate("claude", index, buckets),
                )
            } else if let Some(nodes) = conv.grok_responses {
                return grok(
                    nodes,
                    conv.grok_meta_day.or(conv.create_time).or(conv.created_at),
                    default,
                    index,
                    buckets,
                );
            } else {
                return Err("Unrecognized export format: expected a chat conversation");
            }
        }
    }
    .ok_or(INCOMPLETE)
}

pub(super) fn grok(
    nodes: Vec<GrokNode>,
    day: Option<String>,
    default: Option<&str>,
    index: usize,
    buckets: &mut Buckets,
) -> Result<(), &'static str> {
    let nodes: BTreeMap<_, _> = nodes.into_iter().map(|n| (n.id.clone(), n)).collect();
    let mut ordered: Vec<_> = nodes.values().collect();
    let tree = ordered
        .iter()
        .any(|node| node.parent.as_ref().is_some_and(|p| nodes.contains_key(p)));
    if !tree {
        ordered.sort_by_key(|node| (node.sort_secs, node.file_index));
    }
    let ids: HashMap<_, _> = ordered
        .iter()
        .enumerate()
        .map(|(i, n)| (&n.id, i))
        .collect();
    let turns: Vec<_> = ordered
        .iter()
        .enumerate()
        .map(|(i, node)| Turn {
            parent: if tree {
                node.parent.as_ref().and_then(|p| ids.get(p).copied())
            } else {
                i.checked_sub(1)
            },
            speaker: if node.kind == GrokNodeKind::Assistant
                && (node.output_tokens > 0 || node.attachment_tokens > 0)
            {
                Speaker::Assistant
            } else if node.prompt || node.kind == GrokNodeKind::Assistant {
                Speaker::Prompt
            } else {
                Speaker::Context
            },
            day: node.day.as_deref().or(day.as_deref()),
            model: node.model.as_deref(),
            size: if node.kind == GrokNodeKind::Ignored {
                node.context_tokens
            } else {
                node.ancestor_contribution()
            }
            .saturating_sub(node.legacy_result_tokens)
            .saturating_add(node.result_tokens),
            output: node.output_tokens.saturating_add(node.attachment_tokens),
            steps: &node.steps,
        })
        .collect();
    walk("grok", default, &turns, aggregate("grok", index, buckets)).ok_or(INCOMPLETE)
}

pub(super) struct ToolPart {
    id: Option<String>,
    pub(super) tokens: u64,
}

impl ToolPart {
    pub(super) fn anonymous(tokens: u64) -> Self {
        Self { id: None, tokens }
    }

    fn read(value: &Value) -> Self {
        let id = ["toolCallId", "tool_call_id", "callId", "call_id", "id"]
            .iter()
            .find_map(|key| match value.get(key)? {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
        Self {
            id,
            tokens: estimate_nested_text_tokens(value),
        }
    }
}

pub(super) fn append_steps(out: &mut Vec<ToolPart>, value: &Value) {
    if let Some(values) = value.as_array() {
        out.extend(values.iter().map(ToolPart::read));
    } else if !value.is_null() {
        out.push(ToolPart::read(value));
    }
}

// A step can mirror part or all of a top-level list. Keep first-seen
// step order. Without IDs there is only the position within each list.
pub(super) fn merge_results(sources: [Vec<ToolPart>; 4]) -> Vec<ToolPart> {
    let mut positions = HashMap::new();
    let mut ordered: Vec<ToolPart> = Vec::new();
    for source in sources {
        for (index, part) in source.into_iter().enumerate() {
            let key = (part.id.clone(), if part.id.is_none() { index } else { 0 });
            let at = *positions.entry(key).or_insert(ordered.len());
            if at == ordered.len() {
                ordered.push(part);
            } else {
                ordered[at].tokens = ordered[at].tokens.max(part.tokens);
            }
        }
    }
    ordered
}

// A result can arrive out of call order. Never drop an already written prefix.
pub(super) fn grok_steps(calls: &[ToolPart], results: &[ToolPart]) -> Vec<u64> {
    let mut by_id = HashMap::new();
    let mut prefix = 0u64;
    let mut ordered = Vec::new();
    for call in calls {
        prefix = prefix.saturating_add(call.tokens);
        ordered.push(prefix);
        if let Some(id) = call.id.as_deref() {
            by_id.insert(id, prefix);
        }
    }
    let mut read = 0u64;
    let mut written = 0u64;
    let mut steps = Vec::new();
    for (i, result) in results.iter().enumerate() {
        if result.tokens == 0 {
            continue;
        }
        let upto = result
            .id
            .as_deref()
            .and_then(|id| by_id.get(id))
            .or_else(|| ordered.get(i));
        written = written.max(upto.copied().unwrap_or(0));
        read = read.saturating_add(result.tokens);
        steps.push(read.saturating_add(written));
    }
    steps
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
        assert_eq!(window(&case.app, &case.model), case.window, "{}", case.name);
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
