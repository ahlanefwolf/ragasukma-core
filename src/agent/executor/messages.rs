use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, RwLock};

use crate::agent::compressor::{
    compact_tool_output_smart, estimate_message_tokens, estimate_tokens, summarize_evicted_messages,
};
use crate::agent::models::Message;
use crate::agent::tools::expand_file_tags;
use crate::llm::v1_engine::{V1Message, V1ToolCall};

/// How many of the newest messages are loaded from the database for one turn.
///
/// Sized above [`MAX_HISTORY_MESSAGES`] so epoch compaction has headroom to summarize
/// evicted turns without reading unbounded session histories.
pub const TURN_HISTORY_TAIL_LIMIT: i64 = 120;

/// Hard cap on how many live history messages are sent to the model before an epoch
/// compaction triggers.
///
/// Kept generous so large-context models (e.g. 48k+ history budgets) are governed by
/// their token budget rather than prematurely evicting after just ~12 tool calls.
pub const MAX_HISTORY_MESSAGES: usize = 80;

/// Minimum live tail messages kept after an epoch compaction so the model always
/// retains the active turn's recent tool calls and observations.
const MIN_RETAINED_TAIL_MESSAGES: usize = 8;

/// Cap on the cumulative frozen compaction summary so multi-epoch sessions do not let
/// the summary itself grow unbounded.
const MAX_EPOCH_SUMMARY_CHARS: usize = 4_000;

/// Frozen compaction boundary for one session.
///
/// Instead of mutating older messages on every single iteration (which invalidates
/// provider KV prompt caches on Anthropic, OpenAI/Codex, and Gemini), history remains
/// strictly append-only until the live slice crosses `history_token_budget` or
/// `MAX_HISTORY_MESSAGES`. At that point we compact ONCE down to ~50% of the budget
/// (hysteresis) and freeze `(keep_from_seq, summary_text)` here. All subsequent
/// iterations in the epoch reuse the exact same prefix byte-for-byte.
#[derive(Debug, Clone)]
struct SessionCompactionEpoch {
    keep_from_seq: i64,
    summary_text: String,
}

static SESSION_COMPACTION_EPOCHS: LazyLock<RwLock<HashMap<String, SessionCompactionEpoch>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Per-session cache of `@file` tag expansions keyed by `message.id`.
///
/// Re-reading `@file` from disk on every iteration would rewrite an early `user` message
/// as soon as the agent edits that file, busting the entire KV prompt cache from message 1.
static SESSION_EXPANDED_USER_MESSAGES: LazyLock<RwLock<HashMap<String, HashMap<String, String>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Drops all in-memory prefix-stability caches owned by `messages.rs` for `session_id`.
/// Called when a session is deleted or reset.
pub fn cleanup_session_messages_cache(session_id: &str) {
    if let Ok(mut epochs) = SESSION_COMPACTION_EPOCHS.write() {
        epochs.remove(session_id);
    }
    if let Ok(mut expanded) = SESSION_EXPANDED_USER_MESSAGES.write() {
        expanded.remove(session_id);
    }
}

fn expand_user_message_stable(
    session_id: &str,
    msg_id: &str,
    raw_content: &str,
    allowed_folders: &[String],
) -> String {
    if !raw_content.contains('@') || allowed_folders.is_empty() {
        return raw_content.to_string();
    }

    if let Ok(guard) = SESSION_EXPANDED_USER_MESSAGES.read()
        && let Some(session_map) = guard.get(session_id)
        && let Some(cached) = session_map.get(msg_id)
    {
        return cached.clone();
    }

    let expanded = expand_file_tags(raw_content, allowed_folders);
    if let Ok(mut guard) = SESSION_EXPANDED_USER_MESSAGES.write() {
        let session_map = guard.entry(session_id.to_string()).or_default();
        // Bound per-session cache entries in case a session spans hundreds of user turns.
        if session_map.len() >= 256 {
            session_map.clear();
        }
        session_map.insert(msg_id.to_string(), expanded.clone());
    }
    expanded
}

fn get_session_epoch(session_id: &str) -> Option<SessionCompactionEpoch> {
    SESSION_COMPACTION_EPOCHS
        .read()
        .ok()
        .and_then(|g| g.get(session_id).cloned())
}

fn set_session_epoch(session_id: &str, epoch: SessionCompactionEpoch) {
    if let Ok(mut guard) = SESSION_COMPACTION_EPOCHS.write() {
        guard.insert(session_id.to_string(), epoch);
    }
}

fn clear_session_epoch(session_id: &str) {
    if let Ok(mut guard) = SESSION_COMPACTION_EPOCHS.write() {
        guard.remove(session_id);
    }
}

fn combine_epoch_summaries(previous: &str, newly_distilled: &str) -> String {
    if previous.trim().is_empty() {
        return newly_distilled.to_string();
    }
    if newly_distilled.trim().is_empty() {
        return previous.to_string();
    }
    let combined = format!("{}\n{}", previous.trim_end(), newly_distilled);
    if combined.chars().count() <= MAX_EPOCH_SUMMARY_CHARS {
        combined
    } else {
        // Keep the newest distillation intact at the tail while preserving the header.
        let keep_chars = MAX_EPOCH_SUMMARY_CHARS.saturating_sub(120);
        let tail: String = combined
            .chars()
            .rev()
            .take(keep_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!(
            "### 🧠 Hierarchical Memory Distillation (Earlier Epochs Truncated):\n...\n{}",
            tail
        )
    }
}

/// Computes the index in `db_messages` where the retained live tail should start when
/// compacting down to `target_tail_budget` (hysteresis target, typically 50% of budget).
fn compute_compaction_tail_start(db_messages: &[Message], target_tail_budget: usize) -> usize {
    if db_messages.len() <= MIN_RETAINED_TAIL_MESSAGES {
        return 0;
    }

    let max_retained_msgs = (MAX_HISTORY_MESSAGES / 2).max(MIN_RETAINED_TAIL_MESSAGES);
    let mut accumulated_tail_tokens = 0usize;
    let mut tail_start_idx = db_messages.len().saturating_sub(1);

    while tail_start_idx > 0 {
        let kept_count = db_messages.len() - tail_start_idx;
        let msg_tok = estimate_message_tokens(&db_messages[tail_start_idx]);
        let over_token_target =
            accumulated_tail_tokens + msg_tok > target_tail_budget && kept_count >= MIN_RETAINED_TAIL_MESSAGES;
        let over_msg_target = kept_count >= max_retained_msgs;
        if over_token_target || over_msg_target {
            break;
        }
        accumulated_tail_tokens += msg_tok;
        tail_start_idx = tail_start_idx.saturating_sub(1);
    }

    // Never start the live tail directly on a `tool` message, which would orphan it from
    // its parent `assistant` message carrying the matching `tool_calls`.
    while tail_start_idx > 0
        && db_messages.get(tail_start_idx).map(|m| m.role.as_str()) == Some("tool")
    {
        tail_start_idx = tail_start_idx.saturating_sub(1);
    }

    tail_start_idx
}

pub fn prepare_turn_messages(
    session_id: &str,
    system_prompt: &str,
    db_messages: &[Message],
    allowed_folders: &[String],
    ephemeral_directive: Option<String>,
    history_token_budget: usize,
) -> Vec<V1Message> {
    prepare_turn_messages_with_dynamic(
        session_id,
        system_prompt,
        None,
        db_messages,
        allowed_folders,
        ephemeral_directive,
        history_token_budget,
    )
}

/// Builds the provider-facing message array with strict prefix stability for KV prompt caching.
///
/// - `static_system_prompt` is pushed as message 0 (cacheable across turns and goals).
/// - `dynamic_system_context` (optional per-turn goal/evidence block) is pushed as message 1
///   so provider adapters can place an independent cache breakpoint on message 0.
/// - Conversation history is strictly append-only within a compaction epoch: older messages
///   are never mutated per-iteration, and epoch compaction only fires when the high watermark
///   (`history_token_budget` or `MAX_HISTORY_MESSAGES`) is crossed, compacting down to ~50%
///   so the next 10–25 iterations enjoy uninterrupted KV-cache hits.
/// - Any `ephemeral_directive` / active diagnostic queue is appended as a trailing `user`
///   message rather than mutating the last `tool` message in place.
#[allow(clippy::too_many_arguments)]
pub fn prepare_turn_messages_with_dynamic(
    session_id: &str,
    static_system_prompt: &str,
    dynamic_system_context: Option<&str>,
    db_messages: &[Message],
    allowed_folders: &[String],
    ephemeral_directive: Option<String>,
    history_token_budget: usize,
) -> Vec<V1Message> {
    let mut v1_messages = Vec::new();

    // 1. Static system prompt (Block 0 — stable across turns & goals for prompt caching)
    v1_messages.push(V1Message {
        role: "system".to_string(),
        content: Some(json!(static_system_prompt)),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        thought_signature: None,
    });

    // 2. Dynamic per-turn goal/evidence context (Block 1 — stable across iterations within a turn)
    if let Some(dyn_ctx) = dynamic_system_context
        && !dyn_ctx.trim().is_empty()
    {
        v1_messages.push(V1Message {
            role: "system".to_string(),
            content: Some(json!(dyn_ctx)),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
        });
    }

    // 3. Epoch-based Watermark Compaction (append-only within an epoch)
    let first_user_msg = db_messages.iter().find(|m| m.role == "user");
    let first_user_id = first_user_msg.map(|m| m.id.as_str());

    let mut active_epoch = get_session_epoch(session_id);

    // Invalidate stale epoch if session history was cleared or rewound past keep_from_seq.
    if let Some(ref ep) = active_epoch
        && !db_messages.iter().any(|m| m.sequence_num >= ep.keep_from_seq)
    {
        clear_session_epoch(session_id);
        active_epoch = None;
    }

    let (frozen_summary_opt, messages_to_send): (Option<String>, Vec<&Message>) =
        if let Some(ep) = active_epoch {
            let live_tail: Vec<&Message> = db_messages
                .iter()
                .filter(|m| m.sequence_num >= ep.keep_from_seq)
                .collect();
            let first_user_extra_tokens = first_user_msg
                .filter(|u| u.sequence_num < ep.keep_from_seq)
                .map(estimate_message_tokens)
                .unwrap_or(0);
            let live_tokens: usize = estimate_tokens(&ep.summary_text)
                + first_user_extra_tokens
                + live_tail.iter().map(|m| estimate_message_tokens(m)).sum::<usize>();

            let can_compact_further = live_tail.len() > MIN_RETAINED_TAIL_MESSAGES;
            let over_high_watermark =
                live_tokens > history_token_budget || live_tail.len() > MAX_HISTORY_MESSAGES;

            if over_high_watermark && can_compact_further {
                // Advance to a new epoch, compacting down to ~50% budget for hysteresis.
                let low_watermark = (history_token_budget / 2).max(1_024);
                let tail_start_idx = compute_compaction_tail_start(db_messages, low_watermark);
                let new_keep_seq = db_messages
                    .get(tail_start_idx)
                    .map(|m| m.sequence_num)
                    .unwrap_or(ep.keep_from_seq);

                if new_keep_seq > ep.keep_from_seq {
                    let prior_rows_pruned_from_db_tail = db_messages
                        .first()
                        .is_some_and(|m| m.sequence_num > ep.keep_from_seq);

                    let summary_text = if prior_rows_pruned_from_db_tail {
                        let newly_evicted: Vec<&Message> = db_messages[..tail_start_idx]
                            .iter()
                            .filter(|m| {
                                m.sequence_num >= ep.keep_from_seq
                                    && Some(m.id.as_str()) != first_user_id
                            })
                            .collect();
                        let delta = summarize_evicted_messages(&newly_evicted);
                        combine_epoch_summaries(&ep.summary_text, &delta)
                    } else {
                        let all_evicted: Vec<&Message> = db_messages[..tail_start_idx]
                            .iter()
                            .filter(|m| Some(m.id.as_str()) != first_user_id)
                            .collect();
                        summarize_evicted_messages(&all_evicted)
                    };

                    let new_epoch = SessionCompactionEpoch {
                        keep_from_seq: new_keep_seq,
                        summary_text: summary_text.clone(),
                    };
                    set_session_epoch(session_id, new_epoch);

                    let kept: Vec<&Message> = db_messages[tail_start_idx..].iter().collect();
                    (Some(summary_text), kept)
                } else {
                    // Cannot advance further; stay on frozen epoch to preserve cache stability.
                    (Some(ep.summary_text), live_tail)
                }
            } else {
                // Inside epoch budget: reuse exact frozen summary & boundary for KV-cache HIT.
                (Some(ep.summary_text), live_tail)
            }
        } else {
            let total_history_tokens: usize =
                db_messages.iter().map(estimate_message_tokens).sum();
            let over_high_watermark = total_history_tokens > history_token_budget
                || db_messages.len() > MAX_HISTORY_MESSAGES;

            if over_high_watermark && db_messages.len() > MIN_RETAINED_TAIL_MESSAGES {
                let low_watermark = (history_token_budget / 2).max(1_024);
                let tail_start_idx = compute_compaction_tail_start(db_messages, low_watermark);

                if tail_start_idx > 0 {
                    let evicted: Vec<&Message> = db_messages[..tail_start_idx]
                        .iter()
                        .filter(|m| Some(m.id.as_str()) != first_user_id)
                        .collect();
                    let summary_text = summarize_evicted_messages(&evicted);
                    let keep_from_seq = db_messages[tail_start_idx].sequence_num;

                    if !summary_text.is_empty() {
                        set_session_epoch(
                            session_id,
                            SessionCompactionEpoch {
                                keep_from_seq,
                                summary_text: summary_text.clone(),
                            },
                        );
                    }

                    let kept: Vec<&Message> = db_messages[tail_start_idx..].iter().collect();
                    let summary_opt = if summary_text.is_empty() {
                        None
                    } else {
                        Some(summary_text)
                    };
                    (summary_opt, kept)
                } else {
                    (None, db_messages.iter().collect())
                }
            } else {
                // Strictly append-only path: send every message untouched.
                (None, db_messages.iter().collect())
            }
        };

    // If an epoch summary exists, emit anchor user messages predating the live tail first,
    // followed by the frozen summary, so both epoch creation and subsequent epoch-reuse
    // iterations produce the exact same prefix byte-for-byte.
    if let Some(ref summary) = frozen_summary_opt {
        let mut emitted_anchor_ids: HashSet<&str> = HashSet::new();
        if let Some(u) = first_user_msg
            && !messages_to_send.iter().any(|m| m.id == u.id)
            && let Some(ref raw) = u.content
        {
            emitted_anchor_ids.insert(u.id.as_str());
            let expanded = expand_user_message_stable(session_id, &u.id, raw, allowed_folders);
            v1_messages.push(V1Message {
                role: "user".to_string(),
                content: Some(json!(expanded)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                thought_signature: None,
            });
        }
        if let Some(last_u) = db_messages.iter().rev().find(|m| m.role == "user")
            && !emitted_anchor_ids.contains(last_u.id.as_str())
            && !messages_to_send.iter().any(|m| m.id == last_u.id)
            && let Some(ref raw) = last_u.content
        {
            let expanded =
                expand_user_message_stable(session_id, &last_u.id, raw, allowed_folders);
            v1_messages.push(V1Message {
                role: "user".to_string(),
                content: Some(json!(expanded)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                thought_signature: None,
            });
        }
        v1_messages.push(V1Message {
            role: "user".to_string(),
            content: Some(json!(summary)),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
        });
    }

    // 4. Bidirectional Tool Call Validation & Mapping
    let mut known_tool_call_ids: HashSet<String> = HashSet::new();
    let mut tool_id_to_name: HashMap<String, String> = HashMap::new();
    for msg in &messages_to_send {
        if msg.role == "assistant"
            && let Some(ref raw_tcs) = msg.tool_calls
            && let Ok(calls) = serde_json::from_str::<Vec<V1ToolCall>>(raw_tcs)
        {
            for call in calls {
                known_tool_call_ids.insert(call.id.clone());
                tool_id_to_name.insert(call.id, call.function.name);
            }
        }
    }

    let mut retained_tool_ids = HashSet::new();
    for msg in &messages_to_send {
        if msg.role == "tool"
            && let Some(ref tcid) = msg.tool_call_id
            && known_tool_call_ids.contains(tcid)
        {
            retained_tool_ids.insert(tcid.clone());
        }
    }

    for msg in messages_to_send {
        // Drop orphaned tool messages whose parent assistant tool_call was pruned out
        if msg.role == "tool"
            && let Some(ref tcid) = msg.tool_call_id
            && !retained_tool_ids.contains(tcid)
        {
            continue;
        }

        let mut tc_parsed: Option<Vec<V1ToolCall>> = msg
            .tool_calls
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok());

        // Bidirectional safety: drop unfulfilled tool_calls so strict API providers do not
        // reject with HTTP 400, WITHOUT mutating fulfilled tool_call arguments per iteration.
        if msg.role == "assistant"
            && let Some(ref mut calls) = tc_parsed
        {
            calls.retain(|c| retained_tool_ids.contains(&c.id));
            if calls.is_empty() {
                tc_parsed = None;
            }
        }

        // If a tool message is directly followed by a user message in history
        // (e.g. previous turn was interrupted or aborted before assistant replied),
        // insert an intermediate assistant acknowledgement so providers never see an
        // unacknowledged tool response directly followed by a new user turn.
        if msg.role == "user"
            && let Some(last_v1) = v1_messages.last()
            && last_v1.role == "tool"
        {
            v1_messages.push(V1Message {
                role: "assistant".to_string(),
                content: Some(json!(
                    "I have executed the requested tool operations and inspected the workspace."
                )),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                thought_signature: None,
            });
        }

        // Position-independent formatting: every live message formats identically regardless
        // of how many newer messages follow it, preserving byte-identical prefixes for KV cache.
        let content_val = if msg.role == "user" {
            msg.content.as_ref().map(|c| {
                let expanded = expand_user_message_stable(session_id, &msg.id, c, allowed_folders);
                json!(expanded)
            })
        } else if msg.role == "tool" {
            let tool_name = msg
                .tool_call_id
                .as_ref()
                .and_then(|id| tool_id_to_name.get(id))
                .map(|s| s.as_str());
            msg.content.as_ref().map(|c| {
                // Always apply the deterministic per-message cap (`is_recent_tail = true`) so
                // oversized outputs are bounded once without ever mutating older prefix entries.
                let capped = compact_tool_output_smart(c, tool_name, true);
                json!(capped)
            })
        } else if msg.role == "assistant" && tc_parsed.is_none() {
            match msg.content.as_ref() {
                Some(c) if !c.trim().is_empty() => Some(json!(c)),
                _ => Some(json!("(Completed tool operations)")),
            }
        } else {
            msg.content.as_ref().map(|c| json!(c))
        };

        v1_messages.push(V1Message {
            role: msg.role.clone(),
            content: content_val,
            tool_calls: tc_parsed,
            tool_call_id: msg.tool_call_id.clone(),
            name: None,
            thought_signature: None,
        });
    }

    // 5. Ephemeral in-memory prodding directive without polluting DB messages
    let mut final_directive = ephemeral_directive;

    // Check if there is an active compiler/diagnostic queue in RAM for this session
    if let Some(diag_queue) = crate::agent::diagnostics::get_session_diagnostic_queue(session_id) {
        let unresolved: Vec<_> = diag_queue.items.iter().filter(|i| !i.resolved).collect();
        if !unresolved.is_empty() {
            let mut diag_msg = format!(
                "⚠️ ACTIVE DIAGNOSTIC REPAIR QUEUE ({} broken file(s) remaining out of {} total):\n",
                unresolved.len(),
                diag_queue.items.len()
            );
            diag_msg.push_str("CRITICAL: Each file below contains multiple error lines. You MUST fix ALL error lines in each file in a SINGLE PASS (read once, edit once per file) before running re-compile:\n\n");
            for (idx, item) in unresolved.iter().take(8).enumerate() {
                let lines_display = if item.lines.is_empty() {
                    "unspecified lines".to_string()
                } else {
                    format!(
                        "lines [{}]",
                        item.lines
                            .iter()
                            .map(|l| l.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                diag_msg.push_str(&format!(
                    "{}. `{}` ({})\n",
                    idx + 1,
                    item.file_path,
                    lines_display
                ));
                for msg in item.error_messages.iter().take(4) {
                    diag_msg.push_str(&format!("   - {}\n", msg));
                }
            }
            diag_msg.push_str("\nINSTRUCTION: Formulate all line fixes for each target file and apply them in a single call using `workspace_edit_file` (use the `edits` array for multiple hunks in one file) or `workspace_write_file`. Only re-run verification once all files are fixed.");

            final_directive = Some(match final_directive {
                Some(prev) => format!("{}\n\n{}", prev, diag_msg),
                None => diag_msg,
            });
        } else if let Some(cmd) = diag_queue.pending_compile_cmd {
            let verify_msg = format!(
                "✅ ALL DIAGNOSTIC ITEMS IN QUEUE ARE MARKED REPAIRED!\nNow execute verification command: `{}` via `workspace_run_command` to verify the build.",
                cmd
            );
            crate::agent::diagnostics::clear_session_diagnostic_queue(session_id);
            final_directive = Some(match final_directive {
                Some(prev) => format!("{}\n\n{}", prev, verify_msg),
                None => verify_msg,
            });
        }
    }

    // Append directives as a trailing user message instead of mutating the last tool message.
    // Leaving the tool message untouched preserves prefix byte-identity on the next iteration.
    if let Some(directive) = final_directive {
        v1_messages.push(V1Message {
            role: "user".to_string(),
            content: Some(serde_json::Value::String(format!(
                "[System Directive]: {}",
                directive
            ))),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            thought_signature: None,
        });
    }

    v1_messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::v1_engine::{V1ToolCall, V1ToolCallFunction};

    fn make_msg(
        id: &str,
        seq: i64,
        role: &str,
        content: Option<&str>,
        tool_calls: Option<String>,
        tool_call_id: Option<&str>,
    ) -> Message {
        Message {
            id: id.to_string(),
            session_id: "sess".to_string(),
            sequence_num: seq,
            role: role.to_string(),
            content: content.map(|s| s.to_string()),
            thought: None,
            tool_calls,
            tool_call_id: tool_call_id.map(|s| s.to_string()),
            status: "success".to_string(),
            token_usage_input: None,
            token_usage_output: None,
            created_at: seq,
        }
    }

    fn make_tc_json(id: &str, name: &str, args: &str) -> String {
        serde_json::to_string(&vec![V1ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: V1ToolCallFunction {
                name: name.to_string(),
                arguments: args.to_string(),
            },
            thought_signature: None,
            extra_content: None,
            provider_specific_fields: None,
        }])
        .unwrap()
    }

    #[test]
    fn prefix_remains_byte_identical_across_append_only_iterations() {
        let sess = format!("prefix-stable-{}", std::process::id());
        cleanup_session_messages_cache(&sess);

        let mut history = vec![make_msg("m0", 1, "user", Some("Inspect project"), None, None)];
        for i in 1..=8 {
            let call_id = format!("call_{i}");
            let big_body = "x".repeat(900);
            history.push(make_msg(
                &format!("a{i}"),
                (i * 2) as i64,
                "assistant",
                None,
                Some(make_tc_json(
                    &call_id,
                    "workspace_write_file",
                    &format!(r#"{{"file_path":"src/f{i}.rs","content":"{big_body}"}}"#),
                )),
                None,
            ));
            history.push(make_msg(
                &format!("t{i}"),
                (i * 2 + 1) as i64,
                "tool",
                Some(&format!("Read output {i}: {}", "y".repeat(800))),
                None,
                Some(&call_id),
            ));
        }

        let snap1 = prepare_turn_messages_with_dynamic(
            &sess,
            "STATIC SYS",
            Some("DYNAMIC GOAL"),
            &history,
            &[],
            Some("Keep going".to_string()),
            48_000,
        );

        // Directive must be appended as a trailing user message, never mutating the last tool msg.
        assert_eq!(snap1.last().unwrap().role, "user");
        assert!(
            snap1
                .last()
                .unwrap()
                .content
                .as_ref()
                .unwrap()
                .as_str()
                .unwrap()
                .contains("[System Directive]: Keep going")
        );
        let last_tool_in_snap1 = &snap1[snap1.len() - 2];
        assert_eq!(last_tool_in_snap1.role, "tool");
        assert!(
            !last_tool_in_snap1
                .content
                .as_ref()
                .unwrap()
                .as_str()
                .unwrap()
                .contains("[System Directive]")
        );

        // Append one more iteration and verify every earlier message is byte-identical.
        history.push(make_msg(
            "a9",
            18,
            "assistant",
            None,
            Some(make_tc_json("call_9", "workspace_read_file", r#"{"file_path":"src/f1.rs"}"#)),
            None,
        ));
        history.push(make_msg("t9", 19, "tool", Some("fn main() {}"), None, Some("call_9")));

        let snap2 = prepare_turn_messages_with_dynamic(
            &sess,
            "STATIC SYS",
            Some("DYNAMIC GOAL"),
            &history,
            &[],
            None,
            48_000,
        );

        let prefix_len = snap1.len() - 1; // exclude ephemeral directive from snap1
        assert_eq!(
            serde_json::to_string(&snap1[..prefix_len]).unwrap(),
            serde_json::to_string(&snap2[..prefix_len]).unwrap(),
            "existing prefix messages must stay byte-identical for KV prompt cache hits"
        );

        cleanup_session_messages_cache(&sess);
    }

    #[test]
    fn epoch_compaction_freezes_summary_until_next_watermark_and_preserves_prefix() {
        let sess = format!("epoch-freeze-{}", std::process::id());
        cleanup_session_messages_cache(&sess);

        let mut history = vec![make_msg("u0", 1, "user", Some("Build feature"), None, None)];
        for i in 1..=14 {
            let cid = format!("c{i}");
            history.push(make_msg(
                &format!("a{i}"),
                (i * 2) as i64,
                "assistant",
                None,
                Some(make_tc_json(&cid, "workspace_read_file", &format!(r#"{{"file_path":"src/m{i}.rs"}}"#))),
                None,
            ));
            history.push(make_msg(
                &format!("t{i}"),
                (i * 2 + 1) as i64,
                "tool",
                Some(&"z".repeat(1_200)),
                None,
                Some(&cid),
            ));
        }

        // Small budget forces Epoch 1 compaction (compacts down to ~50% hysteresis target).
        let budget = 3_500;
        let epoch1_a = prepare_turn_messages(&sess, "SYS", &history, &[], None, budget);
        assert!(
            epoch1_a.iter().any(|m| {
                m.content
                    .as_ref()
                    .and_then(|c| c.as_str())
                    .is_some_and(|s| s.contains("Hierarchical Memory Distillation"))
            }),
            "exceeding budget must produce a frozen epoch summary"
        );

        // Append one small step — still below budget, so prefix must remain 100% identical!
        history.push(make_msg(
            "a15",
            30,
            "assistant",
            None,
            Some(make_tc_json("c15", "workspace_read_file", r#"{"file_path":"src/small.rs"}"#)),
            None,
        ));
        history.push(make_msg("t15", 31, "tool", Some("tiny"), None, Some("c15")));

        let epoch1_b = prepare_turn_messages(&sess, "SYS", &history, &[], None, budget);
        assert_eq!(
            serde_json::to_string(&epoch1_a).unwrap(),
            serde_json::to_string(&epoch1_b[..epoch1_a.len()]).unwrap(),
            "within the same compaction epoch, the frozen summary and prefix must not change"
        );

        cleanup_session_messages_cache(&sess);
    }

    #[test]
    fn file_tag_expansion_stays_immutable_after_file_is_edited() {
        let sess = format!("file-tag-stable-{}", std::process::id());
        cleanup_session_messages_cache(&sess);

        let dir = std::env::temp_dir().join(format!("msg_tag_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "VERSION_ONE").unwrap();

        let roots = vec![dir.to_string_lossy().to_string()];
        let history = vec![make_msg("u1", 1, "user", Some("Check @note.txt"), None, None)];

        let first = prepare_turn_messages(&sess, "SYS", &history, &roots, None, 20_000);
        let first_text = first[1].content.as_ref().unwrap().as_str().unwrap().to_string();
        assert!(first_text.contains("VERSION_ONE"));

        // Mutate the file on disk (simulating an agent edit on a later iteration).
        std::fs::write(&file, "VERSION_TWO").unwrap();

        let second = prepare_turn_messages(&sess, "SYS", &history, &roots, None, 20_000);
        let second_text = second[1].content.as_ref().unwrap().as_str().unwrap();
        assert_eq!(
            first_text, second_text,
            "earlier user message @file expansion must remain immutable so KV cache stays warm"
        );

        cleanup_session_messages_cache(&sess);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostic_repair_queue_instructs_workspace_edit_file_not_python() {
        let sess = format!("diag-no-python-{}", std::process::id());
        cleanup_session_messages_cache(&sess);
        crate::agent::diagnostics::clear_session_diagnostic_queue(&sess);

        crate::agent::diagnostics::set_session_diagnostic_queue(
            &sess,
            vec![crate::agent::diagnostics::DiagnosticTaskItem {
                file_path: "src/lib.rs".to_string(),
                lines: vec![10, 22],
                error_messages: vec!["type mismatch".to_string()],
                resolved: false,
            }],
            Some("cargo check".to_string()),
        );

        let history = vec![make_msg("u1", 1, "user", Some("Fix build"), None, None)];
        let msgs = prepare_turn_messages(&sess, "SYS", &history, &[], None, 20_000);
        let directive_text = msgs
            .last()
            .and_then(|m| m.content.as_ref())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(directive_text.contains("workspace_edit_file"));
        assert!(!directive_text.contains("python3 via `workspace_run_command`"));

        crate::agent::diagnostics::clear_session_diagnostic_queue(&sess);
        cleanup_session_messages_cache(&sess);
    }
}
