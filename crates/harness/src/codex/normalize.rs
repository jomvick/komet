//! Codex app-server notification/item → [`AgentEvent`] mapping, ported from
//! codex.ts's `mapItem`/notification switch.
//!
//! Tolerant by construction: both field spellings the app server has shipped
//! (`delta`/`textDelta`, `exitCode`/`exit_code`, camelCase/snake_case item
//! types) are accepted, and unknown item types map to nothing.

use komet_proto::{AgentEvent, TodoItem, ToolCall};

use crate::errors::typed_error;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Started,
    Completed,
}

fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k))
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    field(v, keys)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// Failing tools keep their output text for the transcript's error chip;
/// success outputs never enter the event stream (the fold caps error
/// summaries at 160 chars and drops the rest). Reads the aggregated-output
/// spellings the app server has used; `None` when the item carries none.
fn item_output_text(item: &Value, is_error: bool) -> Option<String> {
    if !is_error {
        return None;
    }
    ["aggregatedOutput", "aggregated_output", "output"]
        .into_iter()
        .filter_map(|k| item.get(k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The settled print of a completed command, whatever its exit: the whole
/// `aggregatedOutput` plus the exit code the item reported. Carried ONLY as an
/// ephemeral [`AgentEvent::ToolProgress`] snapshot — the durable
/// [`AgentEvent::ToolResult`] keeps its lean success contract (the doc's fold
/// stores an error summary and nothing for a success), so this frame is the one
/// place the human can still read what a successful command printed, which is
/// what the read-only "Shell agent" panel exists to show. `None` when the
/// command printed nothing: a silent command must not add a frame.
fn settled_command_output(item: &Value) -> Option<String> {
    let printed = ["aggregatedOutput", "aggregated_output", "output"]
        .into_iter()
        .filter_map(|k| item.get(k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())?;
    Some(
        match field(item, &["exitCode", "exit_code"]).and_then(Value::as_i64) {
            Some(code) => format!("{printed}\nexit code: {code}"),
            None => printed.to_owned(),
        },
    )
}

/// Delta text under either spelling the app server has used
/// (`delta` on agentMessage, `textDelta` on some reasoning builds).
pub(crate) fn delta_text(params: &Value) -> Option<String> {
    field(params, &["delta", "textDelta"])
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn item_id(params: &Value) -> String {
    str_field(params, &["itemId", "item_id"])
}

/// The parent chip id for a `subAgentActivity` item: the child thread, not the
/// item's own id. Codex emits one marker per activity with a fresh item id
/// (`started`, then `interacted`/`completed` markers) for the SAME child
/// thread; keying the chip on the item id minted a new chip per marker and
/// left the older ones stuck `running`.
pub(crate) fn subagent_activity_id(item: &Value) -> String {
    let thread = str_field(item, &["agentThreadId", "agent_thread_id"]);
    if thread.is_empty() {
        str_field(item, &["id"])
    } else {
        thread
    }
}

/// `params.turn.id` on the turn/* lifecycle notifications.
pub(crate) fn turn_id(params: &Value) -> String {
    params
        .get("turn")
        .map(|t| str_field(t, &["id"]))
        .unwrap_or_default()
}

/// `params.turn.error.message` (turn/completed carries an optional error;
/// turn/failed always should).
pub(crate) fn turn_error_message(params: &Value) -> Option<String> {
    params
        .get("turn")
        .and_then(|t| t.get("error"))
        .filter(|e| !e.is_null())
        .map(|e| {
            let msg = str_field(e, &["message"]);
            if msg.is_empty() { e.to_string() } else { msg }
        })
}

/// `thread/tokenUsage/updated` → last-turn [`AgentEvent::Usage`] plus a
/// [`AgentEvent::ContextWindow`] snapshot from `total` + `modelContextWindow`
/// when the wire carries them.
pub(crate) fn usage_events(params: &Value) -> Vec<AgentEvent> {
    let usage = field(params, &["tokenUsage", "token_usage"]);
    let last = usage.and_then(|u| u.get("last"));
    let total = usage.and_then(|u| u.get("total"));
    let window = field(
        params,
        &[
            "modelContextWindow",
            "model_context_window",
            "contextWindow",
            "context_window",
        ],
    )
    .or_else(|| {
        usage.and_then(|u| {
            field(
                u,
                &[
                    "modelContextWindow",
                    "model_context_window",
                    "contextWindow",
                    "context_window",
                ],
            )
        })
    })
    .and_then(Value::as_u64);

    let count =
        |obj: &Value, keys: &[&str]| field(obj, keys).and_then(Value::as_u64).unwrap_or_default();

    let mut events = Vec::new();
    if let Some(last) = last {
        events.push(AgentEvent::Usage {
            input_tokens: count(last, &["inputTokens", "input_tokens"]),
            cached_input_tokens: count(last, &["cachedInputTokens", "cached_input_tokens"]),
            output_tokens: count(last, &["outputTokens", "output_tokens"]),
            reasoning_tokens: count(
                last,
                &[
                    "reasoningTokens",
                    "reasoning_tokens",
                    "reasoningOutputTokens",
                    "reasoning_output_tokens",
                ],
            ),
            context_limit: window.or_else(|| {
                field(
                    last,
                    &[
                        "contextWindow",
                        "context_window",
                        "contextLimit",
                        "context_limit",
                    ],
                )
                .and_then(Value::as_u64)
            }),
        });
    }

    let gauge = total.or(last);
    if let Some(gauge) = gauge {
        let used = count(gauge, &["totalTokens", "total_tokens"]);
        let input = count(gauge, &["inputTokens", "input_tokens"]);
        let used = if used > 0 { used } else { input };
        if used > 0 || window.unwrap_or(0) > 0 {
            let limit = window.unwrap_or(0);
            let source = if limit > 0 {
                komet_proto::ContextUsageSource::Native
            } else {
                komet_proto::ContextUsageSource::Approximate
            };
            events.push(AgentEvent::ContextWindow {
                stats: komet_proto::ContextUsageStats::window(
                    used,
                    limit,
                    source,
                    input,
                    count(gauge, &["cachedInputTokens", "cached_input_tokens"]),
                    count(gauge, &["outputTokens", "output_tokens"]),
                    count(
                        gauge,
                        &[
                            "reasoningTokens",
                            "reasoning_tokens",
                            "reasoningOutputTokens",
                            "reasoning_output_tokens",
                        ],
                    ),
                ),
            });
        }
    }
    events
}

/// `thread/compacted` is Codex's only compaction notice: it arrives AFTER the
/// fact, with no id and no recap. It produces two events — the gauge (a counter
/// the Context popover can read) and the boundary itself (the line in the
/// thread). Without the second one, a Codex compaction is a number and nothing
/// else. Fresh id per call: two compactions in one run are two rows, not one
/// row rewritten.
pub(crate) fn compacted_events(params: &Value) -> Vec<AgentEvent> {
    let trigger = field(params, &["trigger", "reason", "compactionReason"])
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|trigger| !trigger.trim().is_empty());
    let tokens_before = field(
        params,
        &["preTokens", "pre_tokens", "tokensBefore", "tokens_before"],
    )
    .and_then(Value::as_u64);
    // The gauge keeps a human-readable reason even when the payload has none —
    // it used to show "thread compacted", and that stays the honest label.
    let stats = komet_proto::ContextUsageStats::compaction(
        trigger
            .clone()
            .unwrap_or_else(|| "thread compacted".to_owned()),
    );
    vec![
        AgentEvent::ContextWindow { stats },
        AgentEvent::ContextCompaction {
            id: uuid::Uuid::new_v4().to_string(),
            status: komet_proto::CompactionStatus::Completed,
            trigger,
            tokens_before,
            // Codex reports no post-compaction size: the engine fills this from
            // the next native window, and the UI shows no arrow until then.
            tokens_after: None,
            summary: None,
            summary_delta: None,
            error: None,
        },
    ]
}

/// Tool-shaped Codex items must always close the lifecycle they open: started
/// opens the ToolCall, completed refreshes its metadata and resolves the same
/// stable id (port of codex.ts `toolLifecycle`).
fn tool_lifecycle(phase: Phase, id: String, call: ToolCall, is_error: bool) -> Vec<AgentEvent> {
    match phase {
        Phase::Started => vec![AgentEvent::ToolCall { id, call }],
        Phase::Completed => vec![
            AgentEvent::ToolCall {
                id: id.clone(),
                call,
            },
            AgentEvent::ToolResult {
                id,
                is_error,
                output: None,
                diff: None,
            },
        ],
    }
}

/// A `fileChange` item's `changes` array reduced to the typed [`ToolCall`] the
/// UI renders: a lone `add` is a file write, a lone `update` an edit, anything
/// else (deletes, multi-file changes) a patch.
fn file_change_call(changes: &[(String, String)]) -> ToolCall {
    match changes {
        [(path, kind)] if kind == "add" => ToolCall::WriteFile {
            path: path.clone(),
            content: None,
        },
        [(path, kind)] if kind == "update" => ToolCall::EditFile {
            path: path.clone(),
            old_string: None,
            new_string: None,
        },
        [(path, _)] => ToolCall::ApplyPatch {
            path: Some(path.clone()),
        },
        _ => ToolCall::ApplyPatch { path: None },
    }
}

pub(crate) fn item_type(item: &Value) -> &str {
    item.get("type").and_then(Value::as_str).unwrap_or("")
}

/// Map one `item/started` or `item/completed` payload's item to events.
/// `agentMessage` and `reasoning` flow through their delta channels and are
/// handled by the session loop, not here.
pub(crate) fn map_item(phase: Phase, item: &Value) -> Vec<AgentEvent> {
    let id = str_field(item, &["id"]);
    let status = str_field(item, &["status"]);
    match item_type(item) {
        "commandExecution" | "command_execution" => match phase {
            Phase::Started => vec![AgentEvent::ToolCall {
                id,
                call: ToolCall::Exec {
                    command: str_field(item, &["command"]),
                },
            }],
            Phase::Completed => {
                let exit_code = field(item, &["exitCode", "exit_code"])
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let is_error = status == "failed" || exit_code != 0;
                let mut events = Vec::new();
                // The settled tail first: the engine flushes buffered live
                // output before any durable event, so this snapshot lands
                // after the deltas it completes and never after the result.
                if let Some(text) = settled_command_output(item) {
                    events.push(AgentEvent::ToolProgress {
                        id: id.clone(),
                        text,
                        append: false,
                    });
                }
                events.push(AgentEvent::ToolResult {
                    id,
                    is_error,
                    output: item_output_text(item, is_error),
                    diff: None,
                });
                events
            }
        },
        "fileChange" | "file_change" => {
            let changes: Vec<(String, String)> = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|c| {
                    // Unknown kinds degrade to "update", like codex.ts.
                    let kind = c
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|k| matches!(*k, "add" | "delete" | "update"))
                        .unwrap_or("update");
                    (str_field(c, &["path"]), kind.to_owned())
                })
                .collect();
            tool_lifecycle(
                phase,
                id,
                file_change_call(&changes),
                status == "failed" || status == "declined",
            )
        }
        "mcpToolCall" | "mcp_tool_call" => match phase {
            Phase::Started => {
                let input = item.get("arguments").filter(|v| !v.is_null()).cloned();
                vec![AgentEvent::ToolCall {
                    id,
                    call: ToolCall::Mcp {
                        server: str_field(item, &["server"]),
                        tool: str_field(item, &["tool"]),
                        input,
                    },
                }]
            }
            Phase::Completed => {
                let is_error = status == "failed";
                vec![AgentEvent::ToolResult {
                    id,
                    is_error,
                    output: item_output_text(item, is_error),
                    diff: None,
                }]
            }
        },
        "webSearch" | "web_search" => tool_lifecycle(
            phase,
            id,
            ToolCall::WebSearch {
                query: str_field(item, &["query"]),
            },
            false,
        ),
        "todoList" | "todo_list" => {
            let items = item
                .get("items")
                .and_then(Value::as_array)
                .map(|a| a.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|t| TodoItem {
                    text: str_field(t, &["text"]),
                    done: field(t, &["completed", "done"]).and_then(Value::as_bool) == Some(true),
                })
                .collect();
            tool_lifecycle(phase, id, ToolCall::Todo { items }, false)
        }
        "error" => vec![typed_error(str_field(item, &["message"]), None, None)],
        // A subagent spawn/lifecycle marker on the PARENT thread (multi-agent
        // v2, codex 0.146.x): the parent-feed chip for the child thread. The
        // child's own traffic routes separately (see `route_child_notification`
        // in mod.rs); this is only the spawn tool call the chip folds from.
        "subAgentActivity" | "sub_agent_activity" => {
            let name = str_field(item, &["agentPath"])
                .rsplit('/')
                .find(|s| !s.is_empty())
                .map(|leaf| format!("Agent: {leaf}"))
                .unwrap_or_else(|| "Agent".to_owned());
            tool_lifecycle(
                phase,
                subagent_activity_id(item),
                ToolCall::Unknown {
                    name,
                    input: Some(item.clone()),
                },
                matches!(str_field(item, &["kind"]).as_str(), "failed" | "errored"),
            )
        }
        // reasoning / agentMessage flow through delta channels; the PARENT
        // feed's userMessage items are echoes of prompts we sent (already in
        // the doc). A CHILD thread's userMessage is different — the parent
        // steering its subagent — and is mapped where child items route
        // (mod.rs child branch), not here.
        _ => Vec::new(),
    }
}

/// `item/commandExecution/outputDelta` / `item/fileChange/outputDelta` → an
/// ephemeral [`AgentEvent::ToolProgress`] for the open chip. Silent without
/// both an item id and a non-empty chunk: a delta we cannot attribute to a
/// tool would render as an orphan stream.
pub(crate) fn progress_events(params: &Value) -> Vec<AgentEvent> {
    let id = item_id(params);
    if id.is_empty() {
        return Vec::new();
    }
    let Some(text) = field(params, &["delta", "textDelta"])
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
    else {
        return Vec::new();
    };
    vec![AgentEvent::ToolProgress {
        id,
        text,
        append: true,
    }]
}

/// `turn/plan/updated` → a full plan snapshot on the stable live-plan id.
///
/// Wire shape: `{ "plan": [{ "step": "...", "status": "pending" |
/// "inProgress" | "completed" }] }`; older builds spell the array `items` and
/// the text `text`/`content`. Snapshots are authoritative, so
/// `item/plan/delta` is deliberately unmapped: accumulating deltas on top of
/// the next snapshot would duplicate rows.
pub(crate) fn plan_events(params: &Value) -> Vec<AgentEvent> {
    let Some(plan) = field(params, &["plan", "items", "entries"]).and_then(Value::as_array) else {
        return Vec::new();
    };
    let items = plan
        .iter()
        .map(|entry| TodoItem {
            text: str_field(entry, &["step", "text", "content"]),
            done: matches!(str_field(entry, &["status"]).as_str(), "completed" | "done"),
        })
        .collect();
    vec![
        AgentEvent::ToolCall {
            id: komet_proto::LIVE_PLAN_TOOL_ID.into(),
            call: ToolCall::Todo { items },
        },
        AgentEvent::ToolResult {
            id: komet_proto::LIVE_PLAN_TOOL_ID.into(),
            is_error: false,
            output: None,
            diff: None,
        },
    ]
}

/// The text of a `userMessage` thread item. Codex builds have carried both
/// shapes: a plain `text` field and a `content` array of text blocks.
pub(crate) fn user_message_text(item: &Value) -> Option<String> {
    let text = str_field(item, &["text"]);
    if !text.trim().is_empty() {
        return Some(text);
    }
    let joined: String = item
        .get("content")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    (!joined.trim().is_empty()).then_some(joined)
}

/// The thread a notification is addressed to: `thread/started` carries it at
/// `params.thread.id`, everything else at `params.threadId`. `None` for
/// thread-less methods (old builds, account noise).
pub(crate) fn notification_thread_id(method: &str, params: &Value) -> Option<String> {
    if method == "thread/started" {
        return params
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    field(params, &["threadId", "thread_id"])
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// How a notification addressed to a REGISTERED child thread is handled.
///
/// Exported and pure so the table can be asserted directly. The shape (and
/// the fail-open default) is load-bearing: two shipped bugs in this runtime
/// came from a catch-all that swallowed everything a child emitted —
/// a child's `error` vanished (the agent card stayed running forever) and a
/// swallowed `serverRequest/resolved` left the parent's approvals stuck.
///
/// - `Subagent`: content/lifecycle attributed to the child (item lifecycles,
///   errors, closure) — mapped to tagged [`AgentEvent::Subagent`] events.
/// - `Consumed`: child bookkeeping with no parent or subagent-doc meaning,
///   plus child thread-lifecycle methods that would rewrite PARENT state if
///   let through (`thread/started` repeats, status/name/usage updates).
/// - `Parent`: pass through to the parent path — unknown methods land here BY
///   DESIGN, so a codex update that adds a notification degrades to "the
///   parent sees it", never to silent loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildRoute {
    Subagent,
    Consumed,
    Parent,
}

pub(crate) fn route_child_notification(method: &str) -> ChildRoute {
    match method {
        // Child message/reasoning deltas DO stream on this wire tagged with
        // the child's threadId (live-verified against codex-cli 0.146.1
        // multi-agent capture) — the subagent transcript is token-level live
        // without touching the rollout file. Child TURN ends are the
        // subagent's terminal signal: `thread/closed` fires only via the
        // collab close_agent tool, which real fan-outs never call
        // (live-verified — chips stayed "running" forever without this).
        "item/started"
        | "item/completed"
        | "item/agentMessage/delta"
        | "item/reasoning/textDelta"
        | "item/reasoning/summaryTextDelta"
        | "turn/completed"
        | "turn/failed"
        | "turn/aborted"
        | "error"
        | "thread/closed" => ChildRoute::Subagent,
        // Child turn/status bookkeeping with no subagent meaning: consumed
        // so it can never settle the PARENT turn (the exact bug class the
        // explicit table exists for).
        "turn/started"
        | "thread/status/changed"
        | "thread/tokenUsage/updated"
        // Child chatter with no consumer on this wire. Plan deltas are not
        // accumulated anywhere (the parent's snapshots are authoritative).
        | "item/reasoning/summaryPartAdded"
        | "item/commandExecution/outputDelta"
        | "item/fileChange/outputDelta"
        | "item/fileChange/patchUpdated"
        | "item/plan/delta"
        // A child's plan snapshot must never overwrite the ROOT plan card;
        // the parent thread's own snapshots are mapped in the parent path.
        | "turn/plan/updated"
        | "turn/diff/updated"
        | "thread/name/updated"
        | "thread/settings/updated"
        | "rawResponseItem/completed"
        // Child-owned thread lifecycle that maps onto PARENT state in a
        // naive passthrough (archived/compacted), plus repeat thread/started.
        | "thread/archived"
        | "thread/unarchived"
        | "thread/compacted"
        | "thread/started" => ChildRoute::Consumed,
        // Unknown or parent-owned (approvals bookkeeping, account noise).
        _ => ChildRoute::Parent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_message_text_accepts_both_shapes() {
        assert_eq!(
            user_message_text(&json!({"text": "steer"})),
            Some("steer".into())
        );
        assert_eq!(
            user_message_text(&json!({"content": [
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"},
            ]})),
            Some("a\n\nb".into())
        );
        assert_eq!(user_message_text(&json!({"text": "  "})), None);
        assert_eq!(user_message_text(&json!({})), None);
    }

    #[test]
    fn failing_command_execution_carries_output_text() {
        let completed = map_item(
            Phase::Completed,
            &json!({"type": "command_execution", "id": "c1", "status": "failed", "exit_code": 1, "aggregatedOutput": "boom: no such file"}),
        );
        assert!(
            completed.iter().any(
                |e| matches!(e, AgentEvent::ToolResult { id, output: Some(o), is_error: true, .. } if id == "c1" && o == "boom: no such file")
            ),
            "{completed:?}"
        );
        // Success results stay lean: no output transmitted.
        let completed = map_item(
            Phase::Completed,
            &json!({"type": "command_execution", "id": "c2", "status": "completed", "exit_code": 0, "aggregatedOutput": "ok"}),
        );
        assert!(
            completed.iter().all(|e| !matches!(
                e,
                AgentEvent::ToolResult {
                    output: Some(_),
                    ..
                }
            )),
            "{completed:?}"
        );
    }

    #[test]
    fn delta_accepts_both_spellings() {
        assert_eq!(delta_text(&json!({"delta": "a"})), Some("a".into()));
        assert_eq!(delta_text(&json!({"textDelta": "b"})), Some("b".into()));
        assert_eq!(delta_text(&json!({"delta": ""})), None);
        assert_eq!(delta_text(&json!({})), None);
    }

    #[test]
    fn command_execution_maps_exit_code_to_error() {
        let started = map_item(
            Phase::Started,
            &json!({"type": "commandExecution", "id": "c1", "command": "ls"}),
        );
        assert_eq!(
            started,
            vec![AgentEvent::ToolCall {
                id: "c1".into(),
                call: ToolCall::Exec {
                    command: "ls".into()
                },
            }]
        );
        let completed = map_item(
            Phase::Completed,
            &json!({"type": "command_execution", "id": "c1", "status": "completed", "exit_code": 2}),
        );
        assert_eq!(
            completed,
            vec![AgentEvent::ToolResult {
                id: "c1".into(),
                is_error: true,
                output: None,
                diff: None,
            }]
        );
    }

    #[test]
    fn file_change_variants_map_to_typed_calls() {
        let add = map_item(
            Phase::Started,
            &json!({"type": "fileChange", "id": "f1", "changes": [{"path": "/a.rs", "kind": "add"}]}),
        );
        assert_eq!(
            add,
            vec![AgentEvent::ToolCall {
                id: "f1".into(),
                call: ToolCall::WriteFile {
                    path: "/a.rs".into(),
                    content: None
                },
            }]
        );
        let update = map_item(
            Phase::Completed,
            &json!({"type": "fileChange", "id": "f2", "status": "declined",
                    "changes": [{"path": "/b.rs", "kind": "update"}]}),
        );
        assert_eq!(
            update,
            vec![
                AgentEvent::ToolCall {
                    id: "f2".into(),
                    call: ToolCall::EditFile {
                        path: "/b.rs".into(),
                        old_string: None,
                        new_string: None
                    },
                },
                AgentEvent::ToolResult {
                    id: "f2".into(),
                    is_error: true,
                    output: None,
                    diff: None,
                },
            ]
        );
        let multi = map_item(
            Phase::Started,
            &json!({"type": "fileChange", "id": "f3",
                    "changes": [{"path": "/a"}, {"path": "/b", "kind": "delete"}]}),
        );
        assert_eq!(
            multi,
            vec![AgentEvent::ToolCall {
                id: "f3".into(),
                call: ToolCall::ApplyPatch { path: None },
            }]
        );
    }

    #[test]
    fn usage_reads_last_snapshot_under_both_spellings() {
        let events =
            usage_events(&json!({"tokenUsage": {"last": {"inputTokens": 42, "outputTokens": 7}}}));
        assert!(matches!(
            events.as_slice(),
            [
                AgentEvent::Usage {
                    input_tokens: 42,
                    output_tokens: 7,
                    ..
                },
                AgentEvent::ContextWindow { .. },
            ]
        ));
        let events = usage_events(
            &json!({"token_usage": {"last": {"input_tokens": 1, "output_tokens": 2}}}),
        );
        assert!(matches!(
            &events[0],
            AgentEvent::Usage {
                input_tokens: 1,
                output_tokens: 2,
                ..
            }
        ));
        assert!(usage_events(&json!({})).is_empty());
    }

    #[test]
    fn usage_emits_native_window_from_total_and_model_context() {
        let events = usage_events(&json!({
            "tokenUsage": {
                "total": {
                    "totalTokens": 13837,
                    "inputTokens": 13747,
                    "cachedInputTokens": 11008,
                    "outputTokens": 90,
                    "reasoningOutputTokens": 0
                },
                "last": {
                    "totalTokens": 13837,
                    "inputTokens": 13747,
                    "outputTokens": 90
                },
                "modelContextWindow": 258400
            }
        }));
        assert!(matches!(
            &events[0],
            AgentEvent::Usage {
                input_tokens: 13747,
                output_tokens: 90,
                ..
            }
        ));
        match &events[1] {
            AgentEvent::ContextWindow { stats } => {
                assert_eq!(stats.used(), 13837);
                assert_eq!(stats.context_limit, 258400);
                assert_eq!(stats.input_tokens, 13747);
                assert_eq!(stats.cached_input_tokens, 11008);
                assert_eq!(stats.source, komet_proto::ContextUsageSource::Native);
            }
            other => panic!("expected ContextWindow, got {other:?}"),
        }
    }

    #[test]
    fn usage_overshoot_is_capped_to_the_model_window() {
        let events = usage_events(&json!({
            "tokenUsage": {
                "total": { "totalTokens": 3_000_000, "inputTokens": 3_000_000, "outputTokens": 1 },
                "last": { "inputTokens": 3_000_000, "outputTokens": 1 },
                "modelContextWindow": 128000
            }
        }));
        match &events[1] {
            AgentEvent::ContextWindow { stats } => {
                assert_eq!(stats.used(), 128_000);
                assert_eq!(stats.context_limit, 128_000);
                assert_eq!(stats.input_tokens, 3_000_000);
                assert_eq!(stats.source, komet_proto::ContextUsageSource::Native);
            }
            other => panic!("expected ContextWindow, got {other:?}"),
        }
    }

    #[test]
    fn sub_agent_activity_maps_to_a_named_parent_chip() {
        let started = map_item(
            Phase::Started,
            &json!({"type": "subAgentActivity", "id": "call_1", "kind": "started",
                    "agentThreadId": "child-1", "agentPath": "/root/alpha"}),
        );
        assert_eq!(started.len(), 1);
        assert!(matches!(
            &started[0],
            AgentEvent::ToolCall { id, call: ToolCall::Unknown { name, .. } }
                if id == "child-1" && name == "Agent: alpha"
        ));
        // Every marker for the same child thread keys the SAME chip, even with
        // its own fresh item id (real 0.146.x: call_… started, call_… interacted,
        // subagent-completed-… completed).
        let interacted = map_item(
            Phase::Started,
            &json!({"type": "subAgentActivity", "id": "call_2", "kind": "interacted",
                    "agentThreadId": "child-1", "agentPath": "/root/alpha"}),
        );
        assert!(matches!(
            &interacted[0],
            AgentEvent::ToolCall { id, .. } if id == "child-1"
        ));
        let completed = map_item(
            Phase::Completed,
            &json!({"type": "subAgentActivity", "id": "subagent-completed-9", "kind": "completed",
                    "agentThreadId": "child-1", "agentPath": "/root/alpha"}),
        );
        assert!(matches!(
            completed.last(),
            Some(AgentEvent::ToolResult { id, is_error: false, .. }) if id == "child-1"
        ));
    }

    #[test]
    fn output_delta_maps_to_ephemeral_tool_progress() {
        assert_eq!(
            progress_events(&json!({"itemId": "c1", "delta": "building…"})),
            vec![AgentEvent::ToolProgress {
                id: "c1".into(),
                text: "building…".into(),
                append: true,
            }]
        );
        // Nothing to attribute the stream to: no id, or an empty chunk.
        assert!(progress_events(&json!({"delta": "x"})).is_empty());
        assert!(progress_events(&json!({"itemId": "c1", "delta": ""})).is_empty());
    }

    #[test]
    fn command_completion_snapshot_carries_the_settled_print_and_exit_code() {
        // A SUCCESSFUL command's whole output reaches the shell panel as an
        // ephemeral snapshot — and still nothing durable (the ToolResult
        // contract is unchanged).
        let completed = map_item(
            Phase::Completed,
            &json!({"type": "commandExecution", "id": "c1", "status": "completed",
                    "exit_code": 0, "aggregatedOutput": "test result: ok. 90 passed"}),
        );
        assert_eq!(
            completed.first(),
            Some(&AgentEvent::ToolProgress {
                id: "c1".into(),
                text: "test result: ok. 90 passed\nexit code: 0".into(),
                append: false,
            })
        );
        assert!(matches!(
            completed.last(),
            Some(AgentEvent::ToolResult { id, output: None, is_error: false, .. }) if id == "c1"
        ));
        // A command that printed nothing adds no frame at all.
        let silent = map_item(
            Phase::Completed,
            &json!({"type": "commandExecution", "id": "c2", "status": "completed", "exit_code": 0}),
        );
        assert_eq!(
            silent,
            vec![AgentEvent::ToolResult {
                id: "c2".into(),
                is_error: false,
                output: None,
                diff: None,
            }]
        );
    }

    #[test]
    fn codex_plan_update_maps_to_live_todo() {
        let events = plan_events(&json!({
            "threadId": "th-1",
            "turnId": "t-1",
            "plan": [
                {"step": "Inspect repo", "status": "completed"},
                {"step": "Fix bug", "status": "inProgress"},
                {"step": "Run tests", "status": "pending"},
            ]
        }));
        assert_eq!(
            events,
            vec![
                AgentEvent::ToolCall {
                    id: komet_proto::LIVE_PLAN_TOOL_ID.into(),
                    call: ToolCall::Todo {
                        items: vec![
                            TodoItem {
                                text: "Inspect repo".into(),
                                done: true
                            },
                            TodoItem {
                                text: "Fix bug".into(),
                                done: false
                            },
                            TodoItem {
                                text: "Run tests".into(),
                                done: false
                            },
                        ],
                    },
                },
                AgentEvent::ToolResult {
                    id: komet_proto::LIVE_PLAN_TOOL_ID.into(),
                    is_error: false,
                    output: None,
                    diff: None,
                },
            ]
        );
    }

    #[test]
    fn plan_update_accepts_alternate_spellings_and_clears() {
        // Older builds: `items`, `text`/`content`, `done`.
        let events = plan_events(&json!({
            "items": [
                {"text": "a", "status": "done"},
                {"content": "b", "status": "pending"},
            ]
        }));
        assert!(matches!(
            &events[0],
            AgentEvent::ToolCall { call: ToolCall::Todo { items }, .. }
                if items == &vec![
                    TodoItem { text: "a".into(), done: true },
                    TodoItem { text: "b".into(), done: false },
                ]
        ));
        // An empty snapshot is meaningful: it clears the card.
        let cleared = plan_events(&json!({"plan": []}));
        assert!(matches!(
            &cleared[0],
            AgentEvent::ToolCall { call: ToolCall::Todo { items }, .. } if items.is_empty()
        ));
        // No plan key at all: nothing to say.
        assert!(plan_events(&json!({"threadId": "th-1"})).is_empty());
    }

    #[test]
    fn child_plan_updates_never_reach_the_root_card() {
        assert_eq!(
            route_child_notification("turn/plan/updated"),
            ChildRoute::Consumed
        );
        assert_eq!(
            route_child_notification("item/plan/delta"),
            ChildRoute::Consumed
        );
    }

    #[test]
    fn child_routing_table_fails_open_to_parent() {
        // Child content/lifecycle → the subagent path, deltas included
        // (live-verified: child threads stream them on this wire).
        for m in [
            "item/started",
            "item/completed",
            "item/agentMessage/delta",
            "item/reasoning/textDelta",
            "error",
            "thread/closed",
        ] {
            assert_eq!(route_child_notification(m), ChildRoute::Subagent, "{m}");
        }
        // Child TURN ENDS are the subagent's terminal signal…
        for m in ["turn/completed", "turn/aborted", "turn/failed"] {
            assert_eq!(route_child_notification(m), ChildRoute::Subagent, "{m}");
        }
        // …while turn/started stays consumed — and NONE of them may reach
        // the parent turn router.
        assert_eq!(
            route_child_notification("turn/started"),
            ChildRoute::Consumed
        );
        // Child-owned thread lifecycle would rewrite parent state — consumed.
        for m in ["thread/archived", "thread/compacted", "thread/started"] {
            assert_eq!(route_child_notification(m), ChildRoute::Consumed, "{m}");
        }
        // Unknown methods degrade to "parent sees it", never silent loss
        // (the two-shipped-bugs rule).
        for m in [
            "serverRequest/resolved",
            "thread/somethingBrandNew",
            "account/rateLimits/updated",
        ] {
            assert_eq!(route_child_notification(m), ChildRoute::Parent, "{m}");
        }
    }

    #[test]
    fn notification_thread_ids_read_both_shapes() {
        assert_eq!(
            notification_thread_id("thread/started", &json!({"thread": {"id": "th-c"}})),
            Some("th-c".into())
        );
        assert_eq!(
            notification_thread_id(
                "turn/completed",
                &json!({"threadId": "th-1", "turn": {"id": "t"}})
            ),
            Some("th-1".into())
        );
        assert_eq!(
            notification_thread_id("error", &json!({"message": "x"})),
            None
        );
    }

    #[test]
    fn turn_error_extraction() {
        assert_eq!(
            turn_error_message(&json!({"turn": {"id": "t", "error": {"message": "boom"}}})),
            Some("boom".into())
        );
        assert_eq!(turn_error_message(&json!({"turn": {"id": "t"}})), None);
        assert_eq!(turn_error_message(&json!({"turn": {"error": null}})), None);
    }

    /// A Codex compaction is a number AND a line in the thread: the gauge alone
    /// left the thread silent while the popover counted.
    #[test]
    fn thread_compacted_emits_boundary_and_stats() {
        let events = compacted_events(&json!({"trigger": "auto", "preTokens": 190_000}));
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            matches!(
                &events[0],
                AgentEvent::ContextWindow { stats }
                    if stats.compactions_count == 1 && stats.compactions_reason.as_deref() == Some("auto")
            ),
            "{:?}",
            events[0]
        );
        assert!(
            matches!(
                &events[1],
                AgentEvent::ContextCompaction {
                    status: komet_proto::CompactionStatus::Completed,
                    trigger: Some(trigger),
                    tokens_before: Some(190_000),
                    tokens_after: None,
                    ..
                } if trigger == "auto"
            ),
            "{:?}",
            events[1]
        );
    }

    /// The notification usually carries nothing. That is still a compaction
    /// that happened — but the unknown fields stay unknown.
    #[test]
    fn compaction_without_params_still_completes() {
        let events = compacted_events(&json!({}));
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            matches!(
                &events[1],
                AgentEvent::ContextCompaction {
                    status: komet_proto::CompactionStatus::Completed,
                    trigger: None,
                    tokens_before: None,
                    tokens_after: None,
                    summary: None,
                    ..
                }
            ),
            "{:?}",
            events[1]
        );
        assert!(
            matches!(
                &events[0],
                AgentEvent::ContextWindow { stats }
                    if stats.compactions_reason.as_deref() == Some("thread compacted")
            ),
            "the gauge keeps a readable reason"
        );
        // Two compactions in one run must not share a doc part.
        let first = compacted_events(&json!({}));
        let second = compacted_events(&json!({}));
        match (&first[1], &second[1]) {
            (
                AgentEvent::ContextCompaction { id: a, .. },
                AgentEvent::ContextCompaction { id: b, .. },
            ) => assert_ne!(a, b, "each compaction gets its own id"),
            other => panic!("expected compaction events: {other:?}"),
        }
    }
}
