use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    MAX_TOOL_OUTPUT_BYTES, RunContext, agent_command, check_boundary, sanitized_environment,
    with_boundary_user_prompt_metadata,
};
use crate::api::{PlaybackRequest, ReplayMode};
use crate::api::{ReplayError, ReplayErrorKind};
use crate::bridge::claude::ClaudeBridgeHandle;
use crate::bridge::claude_resume::ResumeTransportManifest;
use crate::error::ResultExt;
use crate::io::{
    BoundedFileRead, atomic_write, atomic_write_json, canonicalize, read_confined_regular_file,
    read_regular_file, sha256,
};
use crate::journal::Journal;
use crate::model::{
    CLAUDE_CODE_VERSION_REQUIREMENT, FreshObservation, ReplayOutcome, ReplayPlan, ToolBatch,
    ToolCall, claude_code_version_supported,
};
use crate::process::{ProcessSpec, run_process};

const FRESH_CLAUDE_TOOLS: &[&str] = &["Bash", "Edit", "Glob", "Grep", "MultiEdit", "Read", "Write"];
const STALE_CLAUDE_TOOLS: &[&str] = &[
    "Agent",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];
const MAX_READ_SCAN_BYTES: usize = 16 * 1024 * 1024;
const MAX_READ_OUTPUT_LINES: usize = 2_000;
const READ_TRUNCATION_NOTICE: &str = "[Read truncated by pvisor replay: scan limit 16777216 bytes; output limit 2000 file lines / 4194304 bytes]";

fn required_str<'a>(value: &'a Value, field: &str, context: &str) -> Result<&'a str, ReplayError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ReplayError::trajectory(format!("{context} has no {field}")))
}

pub(super) fn execute(
    plan: &ReplayPlan,
    context: &RunContext<'_>,
    journal: &mut Journal,
) -> Result<ReplayOutcome, ReplayError> {
    run_claude(plan, context, journal)
}

fn claude_boundary_tool_use_ids(plan: &ReplayPlan) -> Vec<String> {
    let Some(last_batch) = plan.batches.last() else {
        return Vec::new();
    };
    let Some(events) = plan.native.get("events").and_then(Value::as_array) else {
        return last_batch
            .tool_calls
            .iter()
            .map(|call| call.call_id.clone())
            .collect();
    };
    let last_message_id = last_batch
        .native
        .get("assistant_index")
        .and_then(Value::as_u64)
        .and_then(|index| events.get(index as usize))
        .and_then(|event| event.get("message"))
        .and_then(|message| message.get("id"))
        .and_then(Value::as_str);
    let mut grouped = plan
        .batches
        .iter()
        .rev()
        .take_while(|batch| {
            batch
                .native
                .get("assistant_index")
                .and_then(Value::as_u64)
                .and_then(|index| events.get(index as usize))
                .and_then(|event| event.get("message"))
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                == last_message_id
        })
        .collect::<Vec<_>>();
    grouped.reverse();
    grouped
        .into_iter()
        .flat_map(|batch| batch.tool_calls.iter().map(|call| call.call_id.clone()))
        .collect()
}

fn claude_canonical_messages(canonical: &str) -> Result<Vec<Value>, ReplayError> {
    let events = canonical
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str::<Value>(line).replay_context(
                ReplayErrorKind::Trajectory,
                format!("invalid rebuilt Claude JSONL at line {}", index + 1),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (chain_indices, _) = claude_active_chain(&events)?;
    let source_prompt = chain_indices
        .iter()
        .map(|index| &events[*index])
        .find_map(|event| {
            if event.get("type").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let content = event.get("message")?.get("content")?;
            if content.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            }) {
                return None;
            }
            Some(claude_render_text(content))
        })
        .ok_or_else(|| ReplayError::trajectory("Claude canonical chain has no initial prompt"))?;
    let (turns, _) = parse_claude_turns(&events)?;
    let mut messages = vec![json!({"role": "user", "content": source_prompt})];
    let mut index = 0;
    while index < turns.len() {
        let turn = &turns[index];
        let batch = turn.batch.as_ref().ok_or_else(|| {
            ReplayError::trajectory("text-only Claude turn precedes the canonical replay boundary")
        })?;
        let message_id = batch
            .native
            .get("message_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ReplayError::trajectory("Claude canonical turn has no message ID"))?;
        let mut grouped = vec![(turn, batch)];
        while let Some(next) = turns.get(index + grouped.len()) {
            let Some(next_batch) = next.batch.as_ref() else {
                break;
            };
            if next_batch.native.get("message_id").and_then(Value::as_str) != Some(message_id) {
                break;
            }
            grouped.push((next, next_batch));
        }

        let mut assistant_blocks = Vec::new();
        let mut result_blocks = Vec::new();
        for (grouped_turn, grouped_batch) in &grouped {
            assistant_blocks.extend(claude_canonical_assistant_content(
                &events,
                grouped_turn,
                grouped_batch,
            )?);
            for call in &grouped_batch.tool_calls {
                let mut result = json!({
                    "type": "tool_result",
                    "tool_use_id": call.call_id,
                    "content": call.original_observation,
                });
                if call.original_is_error {
                    result["is_error"] = Value::Bool(true);
                }
                result_blocks.push(result);
            }
        }
        messages.push(json!({"role": "assistant", "content": assistant_blocks}));
        messages.push(json!({"role": "user", "content": result_blocks}));
        index += grouped.len();
    }
    if messages.len() < 3 {
        return Err(ReplayError::trajectory(
            "Claude canonical messages do not end in a replayed tool result",
        ));
    }
    Ok(messages)
}

fn claude_canonical_assistant_content(
    events: &[Value],
    turn: &ParsedClaudeTurn,
    batch: &ToolBatch,
) -> Result<Vec<Value>, ReplayError> {
    let indices = batch
        .native
        .get("assistant_indices")
        .and_then(Value::as_array)
        .ok_or_else(|| ReplayError::trajectory("Claude canonical turn lost assistant events"))?;
    let mut first_text = None;
    let mut first_thinking = None;
    let mut tools = BTreeMap::new();
    for index in indices {
        let index = index
            .as_u64()
            .ok_or_else(|| ReplayError::trajectory("Claude assistant index is not an integer"))?
            as usize;
        for raw in events
            .get(index)
            .and_then(|event| event.get("message"))
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match raw.get("type").and_then(Value::as_str) {
                Some("text") if first_text.is_none() => first_text = Some(raw.clone()),
                Some("thinking") if first_thinking.is_none() => first_thinking = Some(raw.clone()),
                Some("tool_use") => {
                    if let Some(call_id) = raw.get("id").and_then(Value::as_str) {
                        tools
                            .entry(call_id.to_owned())
                            .or_insert_with(|| raw.clone());
                    }
                }
                Some("server_tool_use") => {
                    return Err(ReplayError::new(
                        ReplayErrorKind::UnsupportedVersion,
                        "Claude server_tool_use is not replayable",
                    ));
                }
                _ => {}
            }
        }
    }
    let reasoning = turn
        .signature
        .get("reasoning")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = turn
        .signature
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut output = Vec::new();
    if first_thinking.is_some() || !reasoning.is_empty() {
        let mut block = first_thinking.unwrap_or_else(|| json!({"type": "thinking"}));
        block["thinking"] = Value::String(reasoning.to_owned());
        output.push(block);
    }
    if first_text.is_some() || !text.is_empty() {
        let mut block = first_text.unwrap_or_else(|| json!({"type": "text"}));
        block["text"] = Value::String(text.to_owned());
        if !text.trim().is_empty() {
            output.push(block);
        }
    }
    for call in &batch.tool_calls {
        output.push(tools.remove(&call.call_id).unwrap_or_else(|| {
            json!({
                "type": "tool_use",
                "id": call.call_id,
                "name": call.name,
                "input": call.arguments,
            })
        }));
    }
    if output.is_empty() {
        return Err(ReplayError::trajectory(
            "Claude canonical assistant turn has no model-visible content",
        ));
    }
    Ok(output)
}

fn claude_render_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn build(request: &PlaybackRequest) -> Result<ReplayPlan, ReplayError> {
    let raw = read_regular_file(&request.trajectory)?;
    let text = std::str::from_utf8(&raw).replay_context(
        ReplayErrorKind::Trajectory,
        "Claude trajectory is not UTF-8",
    )?;
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            return Err(ReplayError::trajectory(format!(
                "blank Claude native line at {}",
                index + 1
            )));
        }
        let value: Value = serde_json::from_str(line).replay_context(
            ReplayErrorKind::Trajectory,
            format!("invalid Claude native JSONL at line {}", index + 1),
        )?;
        if !value.is_object() {
            return Err(ReplayError::trajectory(format!(
                "Claude native line {} is not an object",
                index + 1
            )));
        }
        events.push(value);
    }
    let versions: BTreeSet<_> = events
        .iter()
        .filter_map(|event| event.get("version").and_then(Value::as_str))
        .collect();
    if versions.is_empty()
        || versions
            .iter()
            .any(|version| !claude_code_version_supported(version))
    {
        return Err(ReplayError::new(
            ReplayErrorKind::UnsupportedVersion,
            format!(
                "Claude trajectory requires Claude Code {CLAUDE_CODE_VERSION_REQUIREMENT}; got {versions:?}"
            ),
        ));
    }
    let session_ids: BTreeSet<_> = events
        .iter()
        .filter_map(|event| event.get("sessionId").and_then(Value::as_str))
        .collect();
    let session_id = session_ids
        .first()
        .copied()
        .filter(|_| session_ids.len() == 1)
        .ok_or_else(|| {
            ReplayError::trajectory("Claude trajectory must contain exactly one session ID")
        })?
        .to_owned();
    let (turns, active_chain_uuids) = parse_claude_turns(&events)?;
    let mut batches = Vec::new();
    for (turn_index, turn) in turns.iter().enumerate() {
        let Some(batch) = &turn.batch else {
            continue;
        };
        let mut batch = batch.clone();
        batch.ordinal = batches.len() + 1;
        batch.native["turn_index"] = json!(turn_index);
        batches.push(batch);
    }
    check_boundary(request.after_step, batches.len())?;
    for batch in batches.iter().take(request.after_step) {
        for call in &batch.tool_calls {
            let allow_stale =
                request.mode == ReplayMode::PrepareOnly || request.allow_stale_observations;
            validate_claude_tool_policy(call, allow_stale)?;
        }
    }
    let boundary_turn_index = batches[request.after_step - 1].native["turn_index"]
        .as_u64()
        .ok_or_else(|| ReplayError::trajectory("Claude batch lost its logical turn index"))?
        as usize;
    let original_next_action = turns
        .get(boundary_turn_index + 1)
        .map(|turn| turn.signature.clone());
    batches.truncate(request.after_step);
    let boundary_result_index = batches
        .last()
        .and_then(|batch| batch.native.get("terminal_result_index"))
        .and_then(Value::as_u64)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary has no terminal result"))?
        as usize;
    let boundary_uuid = events
        .get(boundary_result_index)
        .and_then(|event| event.get("uuid"))
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary event has no UUID"))?;
    let boundary_position = active_chain_uuids
        .iter()
        .position(|uuid| uuid == boundary_uuid)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary is not on the active chain"))?;
    let mut allowed_uuids: BTreeSet<&str> = active_chain_uuids[..=boundary_position]
        .iter()
        .map(String::as_str)
        .collect();
    for batch in &batches {
        for call in &batch.tool_calls {
            if let Some(uuid) = call.native.get("result_uuid").and_then(Value::as_str) {
                allowed_uuids.insert(uuid);
            }
        }
    }
    if events[..=boundary_result_index].iter().any(|event| {
        main_event(event)
            && event
                .get("uuid")
                .and_then(Value::as_str)
                .is_some_and(|uuid| allowed_uuids.contains(uuid))
            && event.get("pvisorBoundaryPrompt").and_then(Value::as_bool) == Some(true)
    }) {
        return Err(ReplayError::new(
            ReplayErrorKind::UnsupportedVersion,
            "Claude trajectory contains a previous pvisor boundary prompt in the replay prefix; use the original trajectory or choose a boundary before the marker",
        ));
    }
    Ok(ReplayPlan {
        agent: request.agent,
        source_path: canonicalize(
            &request.trajectory,
            ReplayErrorKind::Trajectory,
            "trajectory",
        )?,
        source_sha256: sha256(&raw),
        after_step: request.after_step,
        prefix_model_turns: batches.len(),
        batches,
        native: json!({
            "events": events,
            "session_id": session_id,
            "active_chain_uuids": active_chain_uuids,
            "boundary_result_index": boundary_result_index,
        }),
        original_next_action,
    })
}

#[derive(Debug)]
struct ParsedClaudeTurn {
    signature: Value,
    batch: Option<ToolBatch>,
}

fn parse_claude_turns(
    events: &[Value],
) -> Result<(Vec<ParsedClaudeTurn>, Vec<String>), ReplayError> {
    let (chain_indices, chain_uuids) = claude_active_chain(events)?;
    let chain_positions: BTreeMap<_, _> = chain_uuids
        .iter()
        .enumerate()
        .map(|(position, uuid)| (uuid.clone(), position))
        .collect();
    let result_index = claude_tool_result_index(events)?;
    let mut seen_call_ids = BTreeSet::new();
    let mut turns = Vec::new();
    let mut cursor = 0;

    while cursor < chain_indices.len() {
        let event_index = chain_indices[cursor];
        let event = &events[event_index];
        if event.get("type").and_then(Value::as_str) != Some("assistant") {
            cursor += 1;
            continue;
        }
        let message = event.get("message").unwrap_or(&Value::Null);
        if !matches!(
            message.get("role").and_then(Value::as_str),
            None | Some("assistant")
        ) {
            return Err(ReplayError::trajectory(format!(
                "Claude assistant event {event_index} has an invalid role"
            )));
        }
        let message_id = required_str(message, "id", "Claude assistant message")?.to_owned();
        let mut assistant_indices: Vec<usize> = Vec::new();
        while cursor < chain_indices.len() {
            let candidate_index = chain_indices[cursor];
            let candidate = &events[candidate_index];
            if candidate.get("type").and_then(Value::as_str) != Some("assistant") {
                let Some(&previous_index) = assistant_indices.last() else {
                    break;
                };
                let previous = &events[previous_index];
                let response_incomplete = previous
                    .get("message")
                    .and_then(|value| value.get("stop_reason"))
                    .is_none_or(Value::is_null);
                if !response_incomplete {
                    break;
                }
                let mut lookahead = cursor;
                while lookahead < chain_indices.len()
                    && events[chain_indices[lookahead]]
                        .get("type")
                        .and_then(Value::as_str)
                        != Some("assistant")
                {
                    lookahead += 1;
                }
                if lookahead >= chain_indices.len()
                    || events[chain_indices[lookahead]]
                        .get("message")
                        .and_then(|value| value.get("id"))
                        .and_then(Value::as_str)
                        != Some(message_id.as_str())
                {
                    break;
                }
                cursor = lookahead;
                continue;
            }
            if candidate
                .get("message")
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                != Some(message_id.as_str())
            {
                break;
            }
            assistant_indices.push(candidate_index);
            cursor += 1;
        }

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        let mut terminal_results: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        let mut assistant_chain_positions = Vec::new();
        for &assistant_index in &assistant_indices {
            let assistant_event = &events[assistant_index];
            let assistant_uuid = required_str(assistant_event, "uuid", "Claude assistant event")?;
            if let Some(position) = chain_positions.get(assistant_uuid) {
                assistant_chain_positions.push(*position);
            }
            for block in assistant_event
                .get("message")
                .and_then(|value| value.get("content"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match block.get("type").and_then(Value::as_str) {
                    Some("thinking") => merge_claude_streamed_text(
                        &mut reasoning,
                        block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    Some("text") => merge_claude_streamed_text(
                        &mut text,
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    Some("server_tool_use") => {
                        return Err(ReplayError::new(
                            ReplayErrorKind::UnsupportedVersion,
                            "Claude server_tool_use is not replayable",
                        ));
                    }
                    Some("tool_use") => {
                        let call_id = required_str(block, "id", "Claude tool_use")?.to_owned();
                        if !seen_call_ids.insert(call_id.clone()) {
                            return Err(ReplayError::trajectory(format!(
                                "duplicate Claude tool_use id {call_id}"
                            )));
                        }
                        // Keep later malformed/unsupported calls in the parsed timeline so a
                        // valid earlier boundary remains replayable. Prefix validation above
                        // still rejects them if the user selects one for execution.
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let arguments = block
                            .get("input")
                            .filter(|input| input.is_object())
                            .cloned()
                            .ok_or_else(|| {
                                ReplayError::trajectory(format!(
                                    "Claude tool input for {call_id} is not an object"
                                ))
                            })?;
                        let (result_event_index, result) =
                            result_index.get(&call_id).ok_or_else(|| {
                                ReplayError::trajectory(format!(
                                    "active Claude tool_use {call_id} has no tool_result"
                                ))
                            })?;
                        let result_event = &events[*result_event_index];
                        let result_uuid =
                            required_str(result_event, "uuid", "Claude tool_result event")?;
                        if required_str(result_event, "parentUuid", "Claude tool_result event")?
                            != assistant_uuid
                            || required_str(
                                result_event,
                                "sourceToolAssistantUUID",
                                "Claude tool_result event",
                            )? != assistant_uuid
                        {
                            return Err(ReplayError::trajectory(format!(
                                "Claude tool_result {call_id} does not point to its tool_use event"
                            )));
                        }
                        if let Some(position) = chain_positions.get(result_uuid) {
                            terminal_results
                                .entry(result_uuid.to_owned())
                                .or_insert((*position, *result_event_index));
                        }
                        calls.push(ToolCall {
                            ordinal: calls.len() + 1,
                            call_id,
                            name,
                            arguments,
                            original_observation: result
                                .get("content")
                                .cloned()
                                .unwrap_or(Value::Null),
                            original_is_error: result
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            native: json!({
                                "assistant_index": assistant_index,
                                "assistant_uuid": assistant_uuid,
                                "result_index": result_event_index,
                                "result_uuid": result_uuid,
                            }),
                        });
                    }
                    _ => {}
                }
            }
        }

        let signature = json!({
            "text": text,
            "reasoning": reasoning,
            "tools": calls.iter().map(|call| json!({
                "name": call.name,
                "arguments": call.arguments,
            })).collect::<Vec<_>>(),
        });
        let batch = if calls.is_empty() {
            None
        } else {
            let mut ordered_results = terminal_results.values().copied().collect::<Vec<_>>();
            ordered_results.sort_unstable();
            let (terminal_result, earlier_results) =
                ordered_results.split_last().ok_or_else(|| {
                    ReplayError::trajectory(format!(
                        "Claude assistant turn {message_id} has no tool_result on its active chain"
                    ))
                })?;
            for (result_position, _) in earlier_results {
                if !assistant_chain_positions
                    .iter()
                    .any(|assistant_position| assistant_position > result_position)
                {
                    return Err(ReplayError::trajectory(format!(
                        "Claude assistant turn {message_id} has ambiguous terminal results"
                    )));
                }
            }
            let terminal_result_index = terminal_result.1;
            Some(ToolBatch {
                ordinal: 0,
                native_locator: format!("event:{event_index}"),
                assistant_text: signature["text"].as_str().unwrap_or_default().to_owned(),
                tool_calls: calls,
                native: json!({
                    "assistant_index": event_index,
                    "assistant_indices": assistant_indices,
                    "message_id": message_id,
                    "terminal_result_index": terminal_result_index,
                }),
            })
        };
        turns.push(ParsedClaudeTurn { signature, batch });
    }
    if turns.is_empty() {
        return Err(ReplayError::trajectory(
            "active Claude native chain contains no assistant turns",
        ));
    }
    Ok((turns, chain_uuids))
}

fn claude_active_chain(events: &[Value]) -> Result<(Vec<usize>, Vec<String>), ReplayError> {
    let mut events_by_uuid = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if !main_event(event) {
            continue;
        }
        let uuid = required_str(event, "uuid", "Claude main event")?.to_owned();
        if events_by_uuid.insert(uuid.clone(), index).is_some() {
            return Err(ReplayError::trajectory(format!(
                "duplicate Claude main-chain UUID {uuid}"
            )));
        }
    }
    let leaf_uuid = events
        .iter()
        .rev()
        .find(|event| {
            main_event(event)
                && matches!(
                    event.get("type").and_then(Value::as_str),
                    Some("assistant" | "user")
                )
        })
        .and_then(|event| event.get("uuid"))
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::trajectory("Claude session has no active leaf"))?
        .to_owned();
    let mut reversed_indices = Vec::new();
    let mut reversed_uuids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cursor = Some(leaf_uuid);
    while let Some(uuid) = cursor {
        if !seen.insert(uuid.clone()) {
            return Err(ReplayError::trajectory(format!(
                "cycle in Claude UUID parent chain at {uuid}"
            )));
        }
        let index = *events_by_uuid.get(&uuid).ok_or_else(|| {
            ReplayError::trajectory(format!("Claude active chain lost parent {uuid}"))
        })?;
        reversed_indices.push(index);
        reversed_uuids.push(uuid);
        cursor = match events[index].get("parentUuid") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) if !parent.is_empty() => Some(parent.clone()),
            _ => {
                return Err(ReplayError::trajectory(format!(
                    "Claude event {index} has an invalid parentUuid"
                )));
            }
        };
    }
    reversed_indices.reverse();
    reversed_uuids.reverse();
    Ok((reversed_indices, reversed_uuids))
}

fn claude_tool_result_index(
    events: &[Value],
) -> Result<BTreeMap<String, (usize, Value)>, ReplayError> {
    let mut results = BTreeMap::new();
    for (event_index, event) in events.iter().enumerate() {
        if !main_event(event) || event.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if !matches!(
            event
                .get("message")
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str),
            None | Some("user")
        ) {
            return Err(ReplayError::trajectory(format!(
                "Claude user event {event_index} has an invalid role"
            )));
        }
        for block in event
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let call_id = required_str(block, "tool_use_id", "Claude tool_result")?.to_owned();
            if results
                .insert(call_id.clone(), (event_index, block.clone()))
                .is_some()
            {
                return Err(ReplayError::trajectory(format!(
                    "duplicate Claude tool_result for {call_id}"
                )));
            }
        }
    }
    Ok(results)
}

fn merge_claude_streamed_text(existing: &mut String, incoming: &str) {
    if incoming.is_empty() || incoming == existing || existing.starts_with(incoming) {
        return;
    }
    if existing.is_empty() || incoming.starts_with(existing.as_str()) {
        *existing = incoming.to_owned();
    } else {
        existing.push_str("\n\n");
        existing.push_str(incoming);
    }
}

fn main_event(event: &Value) -> bool {
    event.get("isSidechain").and_then(Value::as_bool) != Some(true)
        && event.get("uuid").and_then(Value::as_str).is_some()
}

fn append_claude_boundary_prompt(canonical: &str, prompt: &str) -> Result<String, ReplayError> {
    let mut events = canonical
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).replay_context(
                ReplayErrorKind::Internal,
                "invalid rebuilt Claude JSONL while appending boundary prompt",
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let boundary = events.last().ok_or_else(|| {
        ReplayError::new(
            ReplayErrorKind::Internal,
            "Claude canonical session is empty",
        )
    })?;
    if boundary.get("type").and_then(Value::as_str) != Some("user")
        || !boundary
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            })
    {
        return Err(ReplayError::new(
            ReplayErrorKind::Internal,
            "Claude canonical session does not end at a boundary tool_result",
        ));
    }
    let boundary_uuid = required_str(boundary, "uuid", "Claude boundary event")
        .map_err(|error| ReplayError::new(ReplayErrorKind::Internal, error.message))?;
    let session_id = required_str(boundary, "sessionId", "Claude boundary event")
        .map_err(|error| ReplayError::new(ReplayErrorKind::Internal, error.message))?;
    let mut event = json!({
        "type": "user",
        "uuid": Uuid::new_v4().to_string(),
        "parentUuid": boundary_uuid,
        "message": {"role": "user", "content": prompt},
        "sessionId": session_id,
        "isSidechain": false,
        "userType": "external",
        "timestamp": boundary
            .get("timestamp")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!("1970-01-01T00:00:00.000Z")),
        "version": boundary
            .get("version")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!("2.1.220")),
        "pvisorBoundaryPrompt": true,
    });
    for field in ["cwd", "gitBranch"] {
        if let Some(value) = boundary.get(field) {
            event[field] = value.clone();
        }
    }
    events.push(event);
    let mut output = events
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .replay_context(
            ReplayErrorKind::Internal,
            "serialize Claude boundary prompt",
        )?
        .join("\n");
    output.push('\n');
    Ok(output)
}

fn claude_session_artifacts(
    canonical: &str,
    mode: ReplayMode,
    prompt: Option<&str>,
) -> Result<(String, String), ReplayError> {
    let native_session = if mode == ReplayMode::ReplayAndContinue {
        if let Some(prompt) = prompt {
            append_claude_boundary_prompt(canonical, prompt)?
        } else {
            canonical.to_owned()
        }
    } else {
        canonical.to_owned()
    };
    Ok((canonical.to_owned(), native_session))
}

fn run_claude(
    plan: &ReplayPlan,
    context: &RunContext<'_>,
    journal: &mut Journal,
) -> Result<ReplayOutcome, ReplayError> {
    let session_id = plan.native["session_id"]
        .as_str()
        .ok_or_else(|| ReplayError::trajectory("Claude plan lost its session ID"))?;
    if context.request.mode == ReplayMode::PrepareOnly {
        let replacements = plan
            .calls()
            .map(|call| {
                (
                    call.call_id.clone(),
                    FreshObservation {
                        call_id: call.call_id.clone(),
                        content: call.original_observation.clone(),
                        is_error: call.original_is_error,
                        return_code: None,
                        duration_ms: 0,
                        truncated: false,
                        metadata: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let canonical = rebuild_claude(plan, &replacements)?;
        let prepared = context.output_dir.join("native/prepared-prefix.jsonl");
        atomic_write(&prepared, canonical.as_bytes())?;
        journal.append(
            "session_prepared",
            [("sha256".into(), json!(sha256(canonical.as_bytes())))],
        )?;
        return Ok(ReplayOutcome {
            status: "prepared".into(),
            reconstructed_path: Some(prepared),
            continued_path: None,
            observations: Vec::new(),
            continued_steps: 0,
            metadata: with_boundary_user_prompt_metadata(
                Map::from_iter([("native_session_id".into(), json!(session_id))]),
                context.request,
                false,
            ),
        });
    }
    let mut replacements = BTreeMap::new();
    let mut observations = Vec::new();
    let mut comparisons = Vec::new();
    let historical_logs = context.output_dir.join("logs/historical-tools");
    fs::create_dir_all(&historical_logs).replay_context(
        ReplayErrorKind::Executor,
        "create Claude historical tool log directory",
    )?;
    for batch in &plan.batches {
        journal.append("batch_started", [("batch".into(), json!(batch.ordinal))])?;
        for call in &batch.tool_calls {
            journal.append(
                "tool_started",
                [
                    ("batch".into(), json!(batch.ordinal)),
                    ("call_id".into(), json!(call.call_id)),
                    ("tool".into(), json!(call.name)),
                ],
            )?;
            let bash_log = historical_logs.join(format!("bash-{}.log", call.ordinal));
            let fresh = execute_claude_tool_with_policy(
                call,
                &context.request.workspace,
                context.request.allow_stale_observations,
                Some(&bash_log),
            )?;
            let degradation_reason = fresh.metadata.get("degradation_reason").cloned();
            replacements.insert(call.call_id.clone(), fresh.clone());
            comparisons.push(json!({
                "call_id": call.call_id,
                "tool": call.name,
                "exact": call.original_observation == fresh.content
                    && call.original_is_error == fresh.is_error
                    && degradation_reason.is_none(),
                "stale": degradation_reason.is_some(),
                "degradation_reason": degradation_reason.clone(),
                "original_is_error": call.original_is_error,
                "replayed_is_error": fresh.is_error,
            }));
            journal.append(
                "tool_finished",
                [
                    ("batch".into(), json!(batch.ordinal)),
                    ("call_id".into(), json!(call.call_id)),
                    ("return_code".into(), json!(fresh.return_code)),
                    ("is_error".into(), json!(fresh.is_error)),
                    ("stale".into(), json!(degradation_reason.is_some())),
                    ("degradation_reason".into(), json!(degradation_reason)),
                    ("duration_ms".into(), json!(fresh.duration_ms)),
                ],
            )?;
            observations.push(fresh);
        }
        journal.append("batch_committed", [("batch".into(), json!(batch.ordinal))])?;
    }
    let canonical = rebuild_claude(plan, &replacements)?;
    let (reconstructed_session, native_session) = claude_session_artifacts(
        &canonical,
        context.request.mode,
        context.request.boundary_user_prompt(),
    )?;
    let reconstructed = context.output_dir.join("native/reconstructed-prefix.jsonl");
    atomic_write(&reconstructed, reconstructed_session.as_bytes())?;
    atomic_write_json(
        &context.output_dir.join("observation-comparison.json"),
        &comparisons,
    )?;
    journal.append(
        "session_rebuilt",
        [("sha256".into(), json!(sha256(canonical.as_bytes())))],
    )?;
    if context.request.mode == ReplayMode::ReplayOnly {
        return Ok(ReplayOutcome {
            status: "replayed".into(),
            reconstructed_path: Some(reconstructed),
            continued_path: None,
            observations,
            continued_steps: 0,
            metadata: with_boundary_user_prompt_metadata(
                Map::from_iter([("native_session_id".into(), json!(session_id))]),
                context.request,
                false,
            ),
        });
    }
    let launch = context
        .launch
        .ok_or_else(|| ReplayError::continuation("Claude continuation has no launch spec"))?;
    if let Some(max_steps) = context.request.max_steps
        && max_steps <= plan.prefix_model_turns
    {
        return Err(ReplayError::continuation(
            "max-steps is exhausted by the replay prefix",
        ));
    }
    let remaining_turns = context
        .request
        .max_steps
        .map(|max_steps| max_steps - plan.prefix_model_turns);
    let config_dir = context.state_dir.join("claude-config");
    let project_key: String = context
        .request
        .workspace
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let native_path = config_dir
        .join("projects")
        .join(project_key)
        .join(format!("{session_id}.jsonl"));
    atomic_write(&native_path, native_session.as_bytes())?;
    let canonical_messages = claude_canonical_messages(&canonical)?;
    let manifest = ResumeTransportManifest::create(
        session_id,
        claude_boundary_tool_use_ids(plan),
        canonical_messages,
        context.nonce.to_owned(),
    )
    .map_err(|error| {
        ReplayError::trajectory(format!(
            "construct Claude Resume Transport manifest: {error}"
        ))
    })?;
    let bridge = ClaudeBridgeHandle::start(
        manifest,
        context.session_id,
        context.request.disable_thinking,
        context.request.boundary_user_prompt(),
    )?;
    journal.append("continuation_started", std::iter::empty())?;
    let mut command = agent_command(&launch.entrypoint, context);
    for (name, value) in bridge.child_environment() {
        command.env(name, value);
    }
    command
        .args(["--verbose", "--output-format=stream-json", "--resume"])
        .arg(session_id);
    if let Some(remaining_turns) = remaining_turns {
        command.args(["--max-turns", &remaining_turns.to_string()]);
    }
    if !context.request.disallowed_tools.is_empty() {
        command.args([
            "--disallowedTools",
            &context.request.disallowed_tools.join(","),
        ]);
    }
    command.args(["--permission-mode", "bypassPermissions", "--print"]);
    command.env("CLAUDE_CONFIG_DIR", &config_dir);
    let log = context.output_dir.join("logs/claude-code.jsonl");
    let output = run_process(ProcessSpec {
        command,
        stdin: Some(context.nonce.as_bytes().to_vec()),
        idle_timeout: None,
        step_finish_limit: None,
        stdout_redirect: None,
        timeout: Duration::from_secs(24 * 60 * 60),
        termination_grace: Duration::from_secs(2),
        pipe_grace: Duration::from_millis(250),
        retained_bytes: MAX_TOOL_OUTPUT_BYTES / 2,
        log_path: log.clone(),
        log_bytes_limit: None,
    })
    .map_err(|error| ReplayError::new(ReplayErrorKind::Continuation, error.message))?;
    let process_error = if output.timed_out
        || (!output.status.success()
            && !expected_claude_max_turn_exit(&output.stdout_tail, remaining_turns))
    {
        let mut rendered = String::from_utf8_lossy(&output.stdout_tail).into_owned();
        if !output.stderr_tail.is_empty() {
            rendered.push('\n');
            rendered.push_str(&String::from_utf8_lossy(&output.stderr_tail));
        }
        Some(ReplayError::classify_continuation(
            format!(
                "Claude continuation exited {}; see {}",
                output.status,
                log.display()
            ),
            &rendered,
        ))
    } else {
        None
    };
    let bridge_result = bridge.finish();
    if let Some(mut process_error) = process_error {
        if let Err(bridge_error) = bridge_result {
            process_error.message = format!(
                "{}; SandboxReplay bridge shutdown/validation also failed: {}",
                process_error.message, bridge_error
            );
        }
        return Err(process_error);
    }
    let bridge_finish = bridge_result?;
    let validated_model_requests = bridge_finish.forwarded_requests;
    let prompt_injected = bridge_finish.prompt_injections > 0;
    let raw_continued = String::from_utf8(read_regular_file(&native_path)?).replay_context(
        ReplayErrorKind::Continuation,
        "continued Claude session is not UTF-8",
    )?;
    let (cleaned, continued_steps) = clean_claude_continuation(
        plan,
        context.nonce,
        &raw_continued,
        context.request.boundary_user_prompt(),
    )?;
    let continued = context.output_dir.join("native/continued-session.jsonl");
    atomic_write(&continued, cleaned.as_bytes())?;
    journal.append(
        "continuation_finished",
        [
            ("return_code".into(), json!(output.status.code())),
            ("continued_steps".into(), json!(continued_steps)),
            (
                "validated_model_requests".into(),
                json!(validated_model_requests),
            ),
            (
                "boundary_user_prompt_injected".into(),
                json!(prompt_injected),
            ),
        ],
    )?;
    Ok(ReplayOutcome {
        status: "completed".into(),
        reconstructed_path: Some(reconstructed),
        continued_path: Some(continued),
        observations,
        continued_steps,
        metadata: with_boundary_user_prompt_metadata(
            Map::from_iter([
                ("native_session_id".into(), json!(session_id)),
                (
                    "validated_model_requests".into(),
                    json!(validated_model_requests),
                ),
                (
                    "model_transport".into(),
                    json!("sandbox-replay-claude-bridge"),
                ),
            ]),
            context.request,
            prompt_injected,
        ),
    })
}

fn validate_claude_tool_policy(
    call: &ToolCall,
    allow_stale_observations: bool,
) -> Result<(), ReplayError> {
    let unsupported = || {
        ReplayError::new(
            ReplayErrorKind::UnsupportedVersion,
            format!(
                "unsupported Claude replay tool call {}({}) inside the selected prefix",
                call.name, call.call_id
            ),
        )
    };
    if call.name == "Find"
        || (!FRESH_CLAUDE_TOOLS.contains(&call.name.as_str())
            && !STALE_CLAUDE_TOOLS.contains(&call.name.as_str()))
        || (call.name == "Bash"
            && call
                .arguments
                .get("run_in_background")
                .and_then(Value::as_bool)
                == Some(true))
    {
        return Err(unsupported());
    }
    let requires_stale = STALE_CLAUDE_TOOLS.contains(&call.name.as_str())
        || (call.original_is_error && claude_arguments_are_invalid(call));
    if requires_stale && !allow_stale_observations {
        return Err(ReplayError::trajectory(format!(
            "Claude tool call {}({}) can only reuse its source observation; pass --allow-stale-observations to opt into degraded replay",
            call.name, call.call_id
        )));
    }
    Ok(())
}

fn execute_claude_tool_with_policy(
    call: &ToolCall,
    workspace: &Path,
    allow_stale_observations: bool,
    bash_log: Option<&Path>,
) -> Result<FreshObservation, ReplayError> {
    validate_claude_tool_policy(call, allow_stale_observations)?;
    let started = Instant::now();
    if call.original_is_error && claude_arguments_are_invalid(call) {
        return replay_original_observation(call, started);
    }
    let (content, is_error, return_code) = match call.name.as_str() {
        "Agent" => {
            return replay_original_observation(call, started);
        }
        "TaskOutput" => {
            return replay_original_observation(call, started);
        }
        "Bash" => {
            let command = call
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let timeout = call
                .arguments
                .get("timeout")
                .and_then(Value::as_u64)
                .map(|milliseconds| Duration::from_millis(milliseconds.clamp(1_000, 600_000)))
                .unwrap_or(Duration::from_secs(120));
            let log = bash_log.ok_or_else(|| {
                ReplayError::new(
                    ReplayErrorKind::Internal,
                    "Claude Bash replay requires a process log path",
                )
            })?;
            let (content, is_error, return_code, truncated) =
                run_bash(command, workspace, timeout, log)?;
            return observation_with_truncation(
                call,
                content,
                is_error,
                return_code,
                started,
                truncated,
            );
        }
        "Read" => {
            let path = tool_path(&call.arguments, workspace, true)?;
            let input = match read_confined_regular_file(workspace, &path, MAX_READ_SCAN_BYTES) {
                Ok(input) => input,
                Err(error) => {
                    return observation(
                        call,
                        format!("Read failed for {}: {error}", path.display()),
                        true,
                        Some(1),
                        started,
                    );
                }
            };
            let offset = call
                .arguments
                .get("offset")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1);
            let limit = call
                .arguments
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let (content, truncated) = format_read_output(input, offset, limit);
            return observation_with_truncation(call, content, false, Some(0), started, truncated);
        }
        "Write" => {
            let path = tool_path(&call.arguments, workspace, true)?;
            let content = call
                .arguments
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            fs::write(&path, content).replay_context(
                ReplayErrorKind::Executor,
                format!("write replay tool target {}", path.display()),
            )?;
            (
                format!("Wrote {} bytes to {}", content.len(), path.display()),
                false,
                Some(0),
            )
        }
        "Edit" => edit_tool(&call.arguments, workspace)?,
        "MultiEdit" => {
            let mut result = String::new();
            for edit in call
                .arguments
                .get("edits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let mut arguments = edit.clone();
                if arguments.get("file_path").is_none() {
                    arguments["file_path"] = call
                        .arguments
                        .get("file_path")
                        .cloned()
                        .unwrap_or(Value::Null);
                }
                let (message, is_error, code) = edit_tool(&arguments, workspace)?;
                if is_error {
                    return observation(call, message, true, code, started);
                }
                result.push_str(&message);
                result.push('\n');
            }
            (result.trim_end().to_owned(), false, Some(0))
        }
        "Glob" => {
            let pattern = call
                .arguments
                .get("pattern")
                .and_then(Value::as_str)
                .unwrap_or("*");
            let root = call
                .arguments
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| workspace.to_path_buf());
            let root = confined_path(workspace, &root, false)?;
            let mut matches = Vec::new();
            walk_files(&root, &mut |path| {
                let relative = path.strip_prefix(&root).unwrap_or(path).to_string_lossy();
                if wildcard_match(pattern, &relative) {
                    matches.push(path.display().to_string());
                }
            })?;
            (matches.join("\n"), false, Some(0))
        }
        "Grep" => {
            let Some(needle) = call
                .arguments
                .get("pattern")
                .or_else(|| call.arguments.get("search"))
                .and_then(Value::as_str)
                .filter(|needle| !needle.is_empty())
            else {
                return observation(
                    call,
                    "Grep failed: pattern/search is missing or empty".into(),
                    true,
                    Some(1),
                    started,
                );
            };
            let root = call
                .arguments
                .get("path")
                .or_else(|| call.arguments.get("files"))
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| workspace.to_path_buf());
            let root = confined_path(workspace, &root, false)?;
            let mut matches = Vec::new();
            walk_files(&root, &mut |path| {
                if let Ok(text) = fs::read_to_string(path) {
                    for (line, content) in text.lines().enumerate() {
                        if content.contains(needle) {
                            matches.push(format!("{}:{}:{}", path.display(), line + 1, content));
                        }
                    }
                }
            })?;
            (matches.join("\n"), false, Some(0))
        }
        "TaskCreate" | "TaskGet" | "TaskList" | "TaskStop" | "TaskUpdate" | "TodoWrite"
        | "WebFetch" | "WebSearch" => {
            return replay_original_observation(call, started);
        }
        other => {
            return Err(ReplayError::new(
                ReplayErrorKind::UnsupportedVersion,
                format!("unsupported Claude replay tool {other}"),
            ));
        }
    };
    observation(call, content, is_error, return_code, started)
}

fn format_read_output(input: BoundedFileRead, offset: u64, limit: u64) -> (String, bool) {
    let text = String::from_utf8_lossy(&input.bytes);
    let skip = usize::try_from(offset.saturating_sub(1)).unwrap_or(usize::MAX);
    let mut lines = text.lines().skip(skip).peekable();
    let line_limit = limit.min(MAX_READ_OUTPUT_LINES as u64) as usize;
    // Reserve room for a visible notice so the complete observation stays bounded.
    let content_limit = MAX_TOOL_OUTPUT_BYTES - READ_TRUNCATION_NOTICE.len() - 1;
    let mut content = String::new();
    let mut selected_lines = 0;
    let mut byte_truncated = false;
    while selected_lines < line_limit {
        let Some(line) = lines.next() else {
            break;
        };
        let separator = usize::from(selected_lines > 0);
        let remaining = content_limit.saturating_sub(content.len());
        if separator > remaining {
            byte_truncated = true;
            break;
        }
        if separator > 0 {
            content.push('\n');
        }
        let remaining = content_limit - content.len();
        let mut end = line.len().min(remaining);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        content.push_str(&line[..end]);
        selected_lines += 1;
        if end < line.len() {
            byte_truncated = true;
            break;
        }
    }
    let more_lines = lines.peek().is_some();
    let line_truncated = limit > MAX_READ_OUTPUT_LINES as u64
        && selected_lines == MAX_READ_OUTPUT_LINES
        && (more_lines || input.truncated);
    // An explicit caller limit is a complete result if its last selected line
    // ended before the scan boundary. A partial final line is never silently whole.
    let scan_truncated = input.truncated
        && line_limit > 0
        && (selected_lines < line_limit || (!more_lines && !text.ends_with('\n')));
    let truncated = byte_truncated || line_truncated || scan_truncated;
    if truncated {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(READ_TRUNCATION_NOTICE);
    }
    (content, truncated)
}

fn claude_arguments_are_invalid(call: &ToolCall) -> bool {
    let string = |name: &str| {
        call.arguments
            .get(name)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
    };
    match call.name.as_str() {
        "Agent" => !(string("description") && string("prompt") && string("subagent_type")),
        "TaskOutput" => !string("task_id"),
        "Bash" => !string("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" => !(string("file_path") || string("path")),
        "Glob" => !string("pattern"),
        "Grep" => !(string("pattern") || string("search")),
        _ => false,
    }
}

fn replay_original_observation(
    call: &ToolCall,
    started: Instant,
) -> Result<FreshObservation, ReplayError> {
    let reason = if call.name == "Agent"
        && call.arguments.get("subagent_type").and_then(Value::as_str) != Some("Explore")
    {
        "stale_agent_side_effects"
    } else if matches!(
        call.name.as_str(),
        "TaskCreate" | "TaskStop" | "TaskUpdate" | "TodoWrite"
    ) {
        "stale_task_state"
    } else {
        "stale_source_observation"
    };
    let mut metadata = BTreeMap::new();
    metadata.insert("opaque_source_observation".into(), json!(reason));
    metadata.insert("degradation_reason".into(), json!(reason));
    metadata.insert("source_call_id".into(), json!(call.call_id));
    Ok(FreshObservation {
        call_id: call.call_id.clone(),
        content: call.original_observation.clone(),
        is_error: call.original_is_error,
        return_code: Some(if call.original_is_error { 1 } else { 0 }),
        duration_ms: started.elapsed().as_millis(),
        truncated: false,
        metadata,
    })
}

fn observation(
    call: &ToolCall,
    content: String,
    is_error: bool,
    return_code: Option<i32>,
    started: Instant,
) -> Result<FreshObservation, ReplayError> {
    observation_with_truncation(call, content, is_error, return_code, started, false)
}

fn observation_with_truncation(
    call: &ToolCall,
    content: String,
    is_error: bool,
    return_code: Option<i32>,
    started: Instant,
    forced_truncated: bool,
) -> Result<FreshObservation, ReplayError> {
    let bytes = content.into_bytes();
    let truncated = forced_truncated || bytes.len() > MAX_TOOL_OUTPUT_BYTES;
    let content = if bytes.len() > MAX_TOOL_OUTPUT_BYTES {
        format!(
            "{}\n[output truncated by pvisor replay]",
            String::from_utf8_lossy(&bytes[..MAX_TOOL_OUTPUT_BYTES])
        )
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(FreshObservation {
        call_id: call.call_id.clone(),
        content: Value::String(content),
        is_error,
        return_code,
        duration_ms: started.elapsed().as_millis(),
        truncated,
        metadata: BTreeMap::new(),
    })
}

fn run_bash(
    command: &str,
    workspace: &Path,
    timeout: Duration,
    log_path: &Path,
) -> Result<(String, bool, Option<i32>, bool), ReplayError> {
    let mut process = Command::new("/bin/bash");
    process.args(["-c", command]).current_dir(workspace);
    sanitized_environment(&mut process, true);
    let output = run_process(ProcessSpec {
        command: process,
        stdin: None,
        idle_timeout: None,
        step_finish_limit: None,
        stdout_redirect: None,
        timeout,
        termination_grace: Duration::from_millis(250),
        pipe_grace: Duration::from_millis(100),
        retained_bytes: MAX_TOOL_OUTPUT_BYTES / 2,
        log_path: log_path.to_path_buf(),
        log_bytes_limit: None,
    })?;
    let mut content = String::from_utf8_lossy(&output.stdout_tail).into_owned();
    if !output.stderr_tail.is_empty() {
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&String::from_utf8_lossy(&output.stderr_tail));
    }
    if output.stdout_truncated || output.stderr_truncated {
        content
            .push_str("\n[output truncated by pvisor replay; full output is in the process log]");
    }
    if output.background_cleanup && !output.timed_out {
        content.push_str("\n[background descendants were terminated after the command exited]");
    }
    if output.timed_out {
        content = format!(
            "Command timed out after {} ms\n{}",
            timeout.as_millis(),
            content
        )
        .trim_end()
        .to_owned();
    }
    Ok((
        content,
        output.timed_out || output.background_cleanup || !output.status.success(),
        if output.timed_out {
            Some(124)
        } else {
            output.status.code()
        },
        output.stdout_truncated || output.stderr_truncated,
    ))
}

fn edit_tool(
    arguments: &Value,
    workspace: &Path,
) -> Result<(String, bool, Option<i32>), ReplayError> {
    let path = tool_path(arguments, workspace, false)?;
    let old = arguments
        .get("old_string")
        .or_else(|| arguments.get("old_str"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let new = arguments
        .get("new_string")
        .or_else(|| arguments.get("new_str"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source = fs::read_to_string(&path).replay_context(
        ReplayErrorKind::Executor,
        format!("read edit target {}", path.display()),
    )?;
    let occurrences = source.matches(old).count();
    let replace_all = arguments
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if occurrences == 0 || (occurrences > 1 && !replace_all) {
        return Ok((
            format!("Edit rejected: old string occurs {occurrences} times"),
            true,
            Some(1),
        ));
    }
    let updated = if replace_all {
        source.replace(old, new)
    } else {
        source.replacen(old, new, 1)
    };
    fs::write(&path, updated).replay_context(
        ReplayErrorKind::Executor,
        format!("write edit target {}", path.display()),
    )?;
    Ok((format!("Updated {}", path.display()), false, Some(0)))
}

fn tool_path(
    arguments: &Value,
    workspace: &Path,
    allow_missing: bool,
) -> Result<PathBuf, ReplayError> {
    let raw = arguments
        .get("file_path")
        .or_else(|| arguments.get("path"))
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::new(ReplayErrorKind::Executor, "tool path is missing"))?;
    confined_path(workspace, Path::new(raw), allow_missing)
}

fn confined_path(
    workspace: &Path,
    path: &Path,
    allow_missing: bool,
) -> Result<PathBuf, ReplayError> {
    let workspace = canonicalize(workspace, ReplayErrorKind::Workspace, "workspace")?;
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    let resolved = if allow_missing && fs::symlink_metadata(&candidate).is_err() {
        let mut existing = candidate.as_path();
        let mut missing = Vec::new();
        while fs::symlink_metadata(existing).is_err() {
            missing.push(
                existing
                    .file_name()
                    .ok_or_else(|| {
                        ReplayError::new(ReplayErrorKind::Executor, "tool path has no file name")
                    })?
                    .to_os_string(),
            );
            existing = existing.parent().ok_or_else(|| {
                ReplayError::new(
                    ReplayErrorKind::Executor,
                    "tool path has no existing parent",
                )
            })?;
        }
        let mut resolved = canonicalize(existing, ReplayErrorKind::Executor, "tool path parent")?;
        for component in missing.iter().rev() {
            resolved.push(component);
        }
        resolved
    } else {
        canonicalize(&candidate, ReplayErrorKind::Executor, "tool path")?
    };
    if !resolved.starts_with(&workspace) {
        return Err(ReplayError::new(
            ReplayErrorKind::Executor,
            format!("tool path escapes workspace: {}", resolved.display()),
        ));
    }
    Ok(resolved)
}

fn walk_files(root: &Path, visit: &mut impl FnMut(&Path)) -> Result<(), ReplayError> {
    if root.is_file() {
        visit(root);
        return Ok(());
    }
    for entry in fs::read_dir(root).replay_context(
        ReplayErrorKind::Executor,
        format!("scan {}", root.display()),
    )? {
        let entry = entry.replay_context(ReplayErrorKind::Executor, "read directory entry")?;
        let file_type = entry
            .file_type()
            .replay_context(ReplayErrorKind::Executor, "read directory entry type")?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            walk_files(&entry.path(), visit)?;
        } else if file_type.is_file() {
            visit(&entry.path());
        }
    }
    Ok(())
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    fn matches(pattern: &[u8], value: &[u8]) -> bool {
        match pattern.split_first() {
            None => value.is_empty(),
            Some((&b'*', rest)) => {
                matches(rest, value) || (!value.is_empty() && matches(pattern, &value[1..]))
            }
            Some((&b'?', rest)) => !value.is_empty() && matches(rest, &value[1..]),
            Some((&character, rest)) => {
                value.first() == Some(&character) && matches(rest, &value[1..])
            }
        }
    }
    matches(pattern.as_bytes(), value.as_bytes())
}

fn rebuild_claude(
    plan: &ReplayPlan,
    replacements: &BTreeMap<String, FreshObservation>,
) -> Result<String, ReplayError> {
    let events = plan.native["events"]
        .as_array()
        .ok_or_else(|| ReplayError::trajectory("Claude plan lost native events"))?;
    let boundary = plan.native["boundary_result_index"]
        .as_u64()
        .ok_or_else(|| ReplayError::trajectory("Claude plan lost boundary"))?
        as usize;
    let boundary_uuid = events
        .get(boundary)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary is outside the native session"))?
        .get("uuid")
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary event has no UUID"))?;
    let active_chain = plan.native["active_chain_uuids"]
        .as_array()
        .ok_or_else(|| ReplayError::trajectory("Claude plan lost its active chain"))?;
    let boundary_chain_position = active_chain
        .iter()
        .position(|uuid| uuid.as_str() == Some(boundary_uuid))
        .ok_or_else(|| ReplayError::trajectory("Claude boundary is not on the active chain"))?;
    let mut allowed_uuids: BTreeSet<String> = active_chain
        .iter()
        .take(boundary_chain_position + 1)
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let selected: BTreeSet<_> = plan.calls().map(|call| call.call_id.as_str()).collect();
    let owner_by_call: BTreeMap<_, _> = plan
        .calls()
        .map(|call| {
            let owner = call
                .native
                .get("assistant_uuid")
                .and_then(Value::as_str)
                .ok_or_else(|| ReplayError::trajectory("Claude tool call lost its owner UUID"))?;
            let result_uuid = call
                .native
                .get("result_uuid")
                .and_then(Value::as_str)
                .ok_or_else(|| ReplayError::trajectory("Claude tool call lost its result UUID"))?;
            let result_index = call
                .native
                .get("result_index")
                .and_then(Value::as_u64)
                .ok_or_else(|| ReplayError::trajectory("Claude tool call lost its result index"))?
                as usize;
            if result_index > boundary {
                return Err(ReplayError::trajectory(
                    "Claude selected result appears after its logical boundary",
                ));
            }
            allowed_uuids.insert(result_uuid.to_owned());
            Ok((call.call_id.as_str(), owner))
        })
        .collect::<Result<_, ReplayError>>()?;
    let mut replaced = BTreeSet::new();
    let mut output_events = Vec::new();
    for event in events.iter().take(boundary + 1) {
        if !main_event(event) {
            continue;
        }
        let event_uuid = required_str(event, "uuid", "Claude canonical event")?;
        if !allowed_uuids.contains(event_uuid) {
            continue;
        }
        let mut updated = event.clone();
        let selected_call_ids = updated
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            .filter_map(|block| block.get("tool_use_id").and_then(Value::as_str))
            .filter(|call_id| selected.contains(call_id))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !selected_call_ids.is_empty() {
            let owners: BTreeSet<_> = selected_call_ids
                .iter()
                .filter_map(|call_id| owner_by_call.get(call_id.as_str()).copied())
                .collect();
            let owner = owners
                .first()
                .copied()
                .filter(|_| owners.len() == 1)
                .ok_or_else(|| {
                    ReplayError::trajectory(
                        "Claude tool_result event combines calls from different assistant events",
                    )
                })?;
            updated["parentUuid"] = Value::String(owner.to_owned());
            updated["sourceToolAssistantUUID"] = Value::String(owner.to_owned());
            if let Some(object) = updated.as_object_mut() {
                object.remove("toolUseResult");
            }
            if let Some(blocks) = updated
                .get_mut("message")
                .and_then(|message| message.get_mut("content"))
                .and_then(Value::as_array_mut)
            {
                for block in blocks {
                    let Some(call_id) = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .filter(|call_id| selected.contains(*call_id))
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    let replacement = replacements.get(&call_id).ok_or_else(|| {
                        ReplayError::trajectory(format!("fresh observation missing for {call_id}"))
                    })?;
                    block["content"] = replacement.content.clone();
                    if replacement.is_error {
                        block["is_error"] = Value::Bool(true);
                    } else if let Some(object) = block.as_object_mut() {
                        object.remove("is_error");
                    }
                    replaced.insert(call_id);
                }
            }
        }
        output_events.push(updated);
    }
    if replaced.len() != selected.len() {
        return Err(ReplayError::trajectory(
            "canonical Claude session did not replace every selected observation",
        ));
    }
    if output_events
        .last()
        .and_then(|event| event.get("uuid"))
        .and_then(Value::as_str)
        != Some(boundary_uuid)
    {
        return Err(ReplayError::trajectory(
            "canonical Claude session does not end at its logical boundary",
        ));
    }
    let mut output = output_events
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .replay_context(ReplayErrorKind::Internal, "serialize Claude native event")?
        .join("\n");
    output.push('\n');
    Ok(output)
}

fn clean_claude_continuation(
    plan: &ReplayPlan,
    nonce: &str,
    raw: &str,
    boundary_prompt: Option<&str>,
) -> Result<(String, usize), ReplayError> {
    let events: Vec<Value> = raw
        .lines()
        .map(|line| {
            serde_json::from_str(line).replay_context(
                ReplayErrorKind::Continuation,
                "parse resumed Claude native event",
            )
        })
        .collect::<Result<_, _>>()?;
    let boundary_uuid = plan.native["events"]
        .as_array()
        .and_then(|events| events.get(plan.native["boundary_result_index"].as_u64()? as usize))
        .and_then(|event| event.get("uuid"))
        .and_then(Value::as_str)
        .ok_or_else(|| ReplayError::trajectory("Claude boundary event has no UUID"))?
        .to_owned();
    let boundary_indexes: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            (event.get("uuid").and_then(Value::as_str) == Some(&boundary_uuid)).then_some(index)
        })
        .collect();
    if boundary_indexes.len() != 1 {
        return Err(ReplayError::continuation(
            "resumed Claude session must contain exactly one boundary observation",
        ));
    }
    let boundary_index = boundary_indexes[0];
    let session_id = plan.native["session_id"]
        .as_str()
        .ok_or_else(|| ReplayError::trajectory("Claude plan lost its session ID"))?;
    let prompt_indexes: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            (index > boundary_index
                && event.get("pvisorBoundaryPrompt").and_then(Value::as_bool) == Some(true)
                && event.get("parentUuid").and_then(Value::as_str) == Some(&boundary_uuid))
            .then_some(index)
        })
        .collect();
    if prompt_indexes.len() > 1 {
        return Err(ReplayError::continuation(
            "resumed Claude session has multiple boundary prompt events",
        ));
    }
    let prompt_index = prompt_indexes.first().copied();
    let prompt_uuid = match (prompt_index, boundary_prompt) {
        (Some(index), Some(prompt)) => {
            let event = &events[index];
            if event.get("type").and_then(Value::as_str) != Some("user")
                || event.get("parentUuid").and_then(Value::as_str) != Some(&boundary_uuid)
                || exact_claude_event_text(event) != Some(prompt)
            {
                return Err(ReplayError::continuation(
                    "Claude boundary prompt event is malformed",
                ));
            }
            Some(required_event_uuid(event, "boundary prompt")?)
        }
        (None, None) => None,
        _ => {
            return Err(ReplayError::continuation(
                "Claude boundary prompt event does not match the configured prompt",
            ));
        }
    };
    let envelope_parent_uuid = prompt_uuid.as_deref().unwrap_or(&boundary_uuid);
    let enqueue_index = events
        .iter()
        .enumerate()
        .skip(boundary_index + 1)
        .find_map(|(index, event)| {
            (event.get("type").and_then(Value::as_str) == Some("queue-operation")
                && event.get("operation").and_then(Value::as_str) == Some("enqueue")
                && event.get("content").and_then(Value::as_str) == Some(nonce)
                && event.get("sessionId").and_then(Value::as_str) == Some(session_id))
            .then_some(index)
        })
        .ok_or_else(|| {
            ReplayError::continuation("Claude native queue resume envelope is incomplete")
        })?;
    let enqueue = events
        .get(enqueue_index)
        .ok_or_else(|| ReplayError::continuation("Claude native resume envelope is incomplete"))?;
    let dequeue = events
        .get(enqueue_index + 1)
        .ok_or_else(|| ReplayError::continuation("Claude native resume envelope is incomplete"))?;
    if enqueue.get("type").and_then(Value::as_str) != Some("queue-operation")
        || enqueue.get("operation").and_then(Value::as_str) != Some("enqueue")
        || enqueue.get("content").and_then(Value::as_str) != Some(nonce)
        || enqueue.get("sessionId").and_then(Value::as_str) != Some(session_id)
        || dequeue.get("type").and_then(Value::as_str) != Some("queue-operation")
        || dequeue.get("operation").and_then(Value::as_str) != Some("dequeue")
        || dequeue.get("sessionId").and_then(Value::as_str) != Some(session_id)
    {
        return Err(ReplayError::continuation(
            "Claude native queue resume envelope is malformed",
        ));
    }
    let first_message = events
        .get(enqueue_index + 2)
        .ok_or_else(|| ReplayError::continuation("Claude native resume envelope is incomplete"))?;
    let (continue_event, no_response_event, nonce_event) =
        if first_message.get("type").and_then(Value::as_str) == Some("user") {
            let no_response_event = events.get(enqueue_index + 3).ok_or_else(|| {
                ReplayError::continuation("Claude native resume envelope is incomplete")
            })?;
            let nonce_event = events.get(enqueue_index + 4).ok_or_else(|| {
                ReplayError::continuation("Claude native resume envelope is incomplete")
            })?;
            (Some(first_message), no_response_event, nonce_event)
        } else if first_message.get("type").and_then(Value::as_str) == Some("assistant") {
            let nonce_event = events.get(enqueue_index + 3).ok_or_else(|| {
                ReplayError::continuation("Claude native resume envelope is incomplete")
            })?;
            (None, first_message, nonce_event)
        } else {
            return Err(ReplayError::continuation(
                "Claude native resume message envelope is malformed",
            ));
        };
    if continue_event.is_some_and(|event| {
        event.get("isMeta").and_then(Value::as_bool) != Some(true)
            || exact_claude_event_text(event) != Some("Continue from where you left off.")
    }) || no_response_event.get("type").and_then(Value::as_str) != Some("assistant")
        || exact_claude_event_text(no_response_event) != Some("No response requested.")
        || nonce_event.get("type").and_then(Value::as_str) != Some("user")
        || exact_claude_event_text(nonce_event) != Some(nonce)
    {
        return Err(ReplayError::continuation(
            "Claude native resume message envelope is malformed",
        ));
    }
    let no_response_uuid = required_event_uuid(no_response_event, "no-response")?;
    let nonce_uuid = required_event_uuid(nonce_event, "nonce")?;
    let mut removed_parent_by_uuid = BTreeMap::new();
    let nonce_index = if let Some(continue_event) = continue_event {
        let continue_uuid = required_event_uuid(continue_event, "continue")?;
        if continue_event.get("parentUuid").and_then(Value::as_str) != Some(envelope_parent_uuid)
            || no_response_event.get("parentUuid").and_then(Value::as_str) != Some(&continue_uuid)
            || nonce_event.get("parentUuid").and_then(Value::as_str) != Some(&no_response_uuid)
        {
            return Err(ReplayError::continuation(
                "Claude resume envelope is not attached directly to the boundary observation",
            ));
        }
        removed_parent_by_uuid.insert(continue_uuid.clone(), envelope_parent_uuid.to_owned());
        removed_parent_by_uuid.insert(no_response_uuid.clone(), continue_uuid);
        enqueue_index + 4
    } else {
        if no_response_event.get("parentUuid").and_then(Value::as_str) != Some(envelope_parent_uuid)
            || nonce_event.get("parentUuid").and_then(Value::as_str) != Some(&no_response_uuid)
        {
            return Err(ReplayError::continuation(
                "Claude resume envelope is not attached directly to the boundary observation",
            ));
        }
        removed_parent_by_uuid.insert(no_response_uuid.clone(), envelope_parent_uuid.to_owned());
        enqueue_index + 3
    };
    removed_parent_by_uuid.insert(nonce_uuid.clone(), no_response_uuid);
    let mut remove_indexes: BTreeSet<usize> = (boundary_index + 1..=nonce_index).collect();
    if let Some(prompt_index) = prompt_index {
        remove_indexes.remove(&prompt_index);
    }
    for (index, event) in events
        .iter()
        .enumerate()
        .take(nonce_index + 1)
        .skip(boundary_index + 1)
    {
        if Some(index) == prompt_index || index >= enqueue_index {
            continue;
        }
        if !valid_claude_resume_preamble(event, session_id) {
            return Err(ReplayError::continuation(
                "unexpected event in Claude resume preamble",
            ));
        }
    }
    let last_prompt_indexes: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            (event.get("type").and_then(Value::as_str) == Some("last-prompt")
                && event.get("lastPrompt").and_then(Value::as_str) == Some(nonce)
                && event.get("sessionId").and_then(Value::as_str) == Some(session_id))
            .then_some(index)
        })
        .collect();
    if last_prompt_indexes.is_empty() {
        return Err(ReplayError::continuation(
            "resumed Claude session has no nonce last-prompt metadata",
        ));
    }
    remove_indexes.extend(last_prompt_indexes);

    let mut attachment_parent = nonce_uuid;
    let mut previous_attachment_order = -1_i8;
    let mut seen_attachment_types = BTreeSet::new();
    loop {
        let matching: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(index, event)| {
                !remove_indexes.contains(index)
                    && event.get("type").and_then(Value::as_str) == Some("attachment")
                    && event.get("parentUuid").and_then(Value::as_str)
                        == Some(attachment_parent.as_str())
            })
            .collect();
        if matching.is_empty() {
            break;
        }
        if matching.len() != 1 {
            return Err(ReplayError::continuation(
                "Claude resume attachment branch is ambiguous",
            ));
        }
        let (index, event) = matching[0];
        let attachment = event.get("attachment").unwrap_or(&Value::Null);
        let attachment_type = attachment
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let attachment_order = match attachment_type {
            "environment" => 0,
            "model" => 1,
            "agent_listing_delta" => 2,
            "skill_listing" => 3,
            "task_reminder" | "todo_reminder" => 4,
            "total_tokens_reminder" => 5,
            "session_context" => 6,
            "date" => 7,
            "remote_session_change" => 8,
            "prompt_snapshot" => 9,
            _ => -1,
        };
        let event_uuid = required_event_uuid(event, "resume attachment")?;
        if !valid_claude_resume_attachment(attachment)
            || !seen_attachment_types.insert(attachment_type.to_owned())
            || attachment_order <= previous_attachment_order
        {
            return Err(ReplayError::continuation(
                "unexpected attachment in Claude resume envelope",
            ));
        }
        previous_attachment_order = attachment_order;
        remove_indexes.insert(index);
        removed_parent_by_uuid.insert(event_uuid.clone(), attachment_parent);
        attachment_parent = event_uuid;
    }

    let mut cleaned_events = Vec::with_capacity(events.len() - remove_indexes.len());
    let mut first_real_assistant: Option<Value> = None;
    for (index, event) in events.into_iter().enumerate() {
        if remove_indexes.contains(&index) {
            continue;
        }
        let mut updated = event;
        if let Some(parent) = updated
            .get("parentUuid")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            let resolved = resolve_claude_parent(parent, &removed_parent_by_uuid)?;
            updated["parentUuid"] = Value::String(resolved);
        }
        if index > boundary_index
            && first_real_assistant.is_none()
            && updated.get("type").and_then(Value::as_str) == Some("assistant")
            && updated.get("isSidechain").and_then(Value::as_bool) != Some(true)
        {
            first_real_assistant = Some(updated.clone());
        }
        cleaned_events.push(updated);
    }
    let first_real_assistant = first_real_assistant
        .ok_or_else(|| ReplayError::continuation("Claude produced no real continuation turn"))?;
    let expected_assistant_parent = prompt_uuid.as_deref().unwrap_or(&boundary_uuid);
    if first_real_assistant
        .get("parentUuid")
        .and_then(Value::as_str)
        != Some(expected_assistant_parent)
    {
        return Err(ReplayError::continuation(
            "first real resumed Claude assistant is not a child of the boundary observation or boundary prompt",
        ));
    }
    for forbidden in [
        nonce,
        "Continue from where you left off.",
        "No response requested.",
    ] {
        if cleaned_events.iter().any(|event| {
            event.get("pvisorBoundaryPrompt").and_then(Value::as_bool) != Some(true)
                && value_contains(event, forbidden)
        }) {
            return Err(ReplayError::continuation(
                "Claude resume transport text remains after native-session cleanup",
            ));
        }
    }
    let cleaned_boundary_index = cleaned_events
        .iter()
        .position(|event| event.get("uuid").and_then(Value::as_str) == Some(&boundary_uuid))
        .ok_or_else(|| ReplayError::continuation("cleaned Claude session lost its boundary"))?;
    let continued_steps = cleaned_events
        .iter()
        .skip(cleaned_boundary_index + 1)
        .filter(|event| {
            main_event(event)
                && event.get("type").and_then(Value::as_str) == Some("assistant")
                && event
                    .get("message")
                    .and_then(|message| message.get("stop_reason"))
                    .is_some_and(|reason| !reason.is_null())
        })
        .count();
    if continued_steps == 0 {
        return Err(ReplayError::continuation(
            "cleaned Claude session has no complete continuation turn",
        ));
    }
    let mut output = cleaned_events
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .replay_context(
            ReplayErrorKind::Internal,
            "serialize cleaned Claude session",
        )?
        .join("\n");
    output.push('\n');
    Ok((output, continued_steps))
}

fn exact_claude_event_text(event: &Value) -> Option<&str> {
    let content = event.get("message")?.get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text);
    }
    let blocks = content.as_array()?;
    if blocks.len() == 1 && blocks[0].get("type").and_then(Value::as_str) == Some("text") {
        return blocks[0].get("text").and_then(Value::as_str);
    }
    None
}

fn required_event_uuid(event: &Value, context: &str) -> Result<String, ReplayError> {
    event
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|uuid| !uuid.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ReplayError::continuation(format!("Claude {context} event lacks a UUID")))
}

fn valid_claude_resume_preamble(event: &Value, session_id: &str) -> bool {
    let absent = |field: &str| event.get(field).filter(|value| !value.is_null()).is_none();
    event.get("type").and_then(Value::as_str) == Some("atis-latch")
        && event.get("sessionId").and_then(Value::as_str) == Some(session_id)
        && event.get("atis").and_then(Value::as_str).is_some()
        && absent("uuid")
        && absent("parentUuid")
        && absent("message")
}

fn valid_claude_reminder_entry(kind: &str, entry: &Value) -> bool {
    // Legacy sessions stored reminder entries as plain non-empty strings;
    // newer releases persist the TodoWrite/task objects verbatim.
    if let Some(entry) = entry.as_str() {
        return !entry.trim().is_empty();
    }
    let Some(entry) = entry.as_object() else {
        return false;
    };
    let string = |field: &str| {
        entry
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    };
    match kind {
        "todo_reminder" => string("content") && string("status"),
        "task_reminder" => {
            (string("id") || entry.get("id").is_some_and(Value::is_u64))
                && string("subject")
                && string("status")
        }
        _ => false,
    }
}

fn valid_claude_resume_attachment(attachment: &Value) -> bool {
    match attachment.get("type").and_then(Value::as_str) {
        Some(kind @ ("task_reminder" | "todo_reminder")) => {
            let Some(content) = attachment.get("content").and_then(Value::as_array) else {
                return false;
            };
            content
                .iter()
                .all(|entry| valid_claude_reminder_entry(kind, entry))
                && attachment.get("itemCount").and_then(Value::as_u64) == Some(content.len() as u64)
        }
        Some("agent_listing_delta") => {
            let Some(added_lines) = attachment.get("addedLines").and_then(Value::as_array) else {
                return false;
            };
            let Some(added_types) = attachment.get("addedTypes").and_then(Value::as_array) else {
                return false;
            };
            attachment.get("isInitial").and_then(Value::as_bool) == Some(true)
                && attachment
                    .get("showConcurrencyNote")
                    .and_then(Value::as_bool)
                    .is_some()
                && added_lines.iter().all(Value::is_string)
                && added_types.iter().all(Value::is_string)
                && added_lines.len() == added_types.len()
                && attachment
                    .get("removedTypes")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
        }
        Some("skill_listing") => {
            let names = attachment.get("names").and_then(Value::as_array);
            attachment.get("isInitial").and_then(Value::as_bool) == Some(true)
                && attachment.get("content").and_then(Value::as_str).is_some()
                && names.is_none_or(|names| {
                    names.iter().all(Value::is_string)
                        && attachment.get("skillCount").and_then(Value::as_u64)
                            == Some(names.len() as u64)
                })
        }
        Some("total_tokens_reminder") => attachment
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                text.starts_with("<total_tokens>") && text.ends_with("</total_tokens>")
            }),
        Some("environment") => attachment.get("snapshot").is_some_and(Value::is_object),
        Some("model") => {
            attachment.get("identity").is_some_and(Value::is_object)
                && attachment.get("text").and_then(Value::as_str).is_some()
        }
        Some("session_context") => attachment.get("context").is_some_and(Value::is_object),
        Some("date") => attachment.get("date").and_then(Value::as_str).is_some(),
        Some("remote_session_change") => {
            attachment.get("commit").and_then(Value::as_str).is_some()
                && attachment.get("pr").and_then(Value::as_str).is_some()
                && attachment
                    .get("sendUserFileHint")
                    .and_then(Value::as_bool)
                    .is_some()
                && attachment
                    .get("managedCommit")
                    .and_then(Value::as_bool)
                    .is_some()
                && attachment
                    .get("managedPr")
                    .and_then(Value::as_bool)
                    .is_some()
        }
        Some("prompt_snapshot") => attachment
            .get("systemPrompt")
            .and_then(Value::as_array)
            .is_some_and(|prompt| !prompt.is_empty() && prompt.iter().all(Value::is_string)),
        _ => false,
    }
}

fn resolve_claude_parent(
    mut parent: String,
    removed_parent_by_uuid: &BTreeMap<String, String>,
) -> Result<String, ReplayError> {
    let mut seen = BTreeSet::new();
    while let Some(next) = removed_parent_by_uuid.get(&parent) {
        if !seen.insert(parent.clone()) {
            return Err(ReplayError::continuation(
                "cycle in Claude resume transport parent chain",
            ));
        }
        parent = next.clone();
    }
    Ok(parent)
}

fn value_contains(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(value) => value.contains(needle),
        Value::Array(values) => values.iter().any(|value| value_contains(value, needle)),
        Value::Object(values) => values.values().any(|value| value_contains(value, needle)),
        _ => false,
    }
}
fn expected_claude_max_turn_exit(stdout: &[u8], max_turns: Option<usize>) -> bool {
    let Some(max_turns) = max_turns else {
        return false;
    };
    for line in String::from_utf8_lossy(stdout).lines().rev() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        return event.get("type").and_then(Value::as_str) == Some("result")
            && event.get("subtype").and_then(Value::as_str) == Some("error_max_turns")
            && event.get("terminal_reason").and_then(Value::as_str) == Some("max_turns")
            && event.get("num_turns").and_then(Value::as_u64) == Some((max_turns + 1) as u64);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{
        MAX_READ_OUTPUT_LINES, MAX_READ_SCAN_BYTES, READ_TRUNCATION_NOTICE,
        append_claude_boundary_prompt, claude_boundary_tool_use_ids, claude_canonical_messages,
        claude_session_artifacts, clean_claude_continuation, execute_claude_tool_with_policy,
        expected_claude_max_turn_exit, format_read_output, rebuild_claude, run_bash,
        valid_claude_resume_attachment, valid_claude_resume_preamble, validate_claude_tool_policy,
        wildcard_match,
    };
    use crate::adapter::{MAX_TOOL_OUTPUT_BYTES, RunContext, build_plan, run};
    use crate::api::{AgentKind, PlaybackRequest, ReplayErrorKind, ReplayMode};
    use crate::bridge::claude_resume::ResumeTransportManifest;
    use crate::io::BoundedFileRead;
    use crate::journal::Journal;
    use crate::model::{FreshObservation, ReplayPlan, ToolBatch, ToolCall};

    #[rstest::rstest]
    #[case::shared("shared")]
    #[case::mixed("mixed")]
    #[case::missing("missing")]
    fn rebuilt_result_events_require_one_selected_owner(#[case] ownership: &str) {
        let mut calls = (0..2)
            .map(|index| {
                let mut call = claude_tool_call("Bash", json!({"command": "true"}));
                call.call_id = format!("call-{index}");
                call.native = json!({
                    "assistant_uuid": "assistant", "result_uuid": "result", "result_index": 2
                });
                call
            })
            .collect::<Vec<_>>();
        if ownership == "mixed" {
            calls[1].native["assistant_uuid"] = json!("other-assistant");
        } else if ownership == "missing" {
            calls[1]
                .native
                .as_object_mut()
                .unwrap()
                .remove("assistant_uuid");
        }
        let replacements = calls
            .iter()
            .map(|call| {
                (
                    call.call_id.clone(),
                    FreshObservation {
                        call_id: call.call_id.clone(),
                        content: json!("fresh"),
                        is_error: false,
                        return_code: Some(0),
                        duration_ms: 0,
                        truncated: false,
                        metadata: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let plan = ReplayPlan {
            agent: AgentKind::ClaudeCode,
            source_path: PathBuf::new(),
            source_sha256: String::new(),
            after_step: 1,
            prefix_model_turns: 1,
            original_next_action: None,
            batches: vec![ToolBatch {
                ordinal: 1,
                native_locator: String::new(),
                assistant_text: String::new(),
                tool_calls: calls,
                native: Value::Null,
            }],
            native: json!({
                "boundary_result_index": 2, "active_chain_uuids": ["root", "assistant", "result"],
                "events": [
                    {"type": "user", "uuid": "root", "parentUuid": null, "message": {"content": "task"}},
                    {"type": "assistant", "uuid": "assistant", "parentUuid": "root", "message": {"content": []}},
                    {"type": "user", "uuid": "result", "parentUuid": "assistant", "sourceToolAssistantUUID": "assistant",
                     "toolUseResult": "discard", "message": {"content": [
                        {"type": "tool_result", "tool_use_id": "call-0", "content": "old"},
                        {"type": "tool_result", "tool_use_id": "call-1", "content": "old"}
                     ]}}
                ]
            }),
        };
        let result = rebuild_claude(&plan, &replacements);
        if ownership == "shared" {
            let events = result
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(events[2]["parentUuid"], "assistant");
            assert_eq!(events[2]["sourceToolAssistantUUID"], "assistant");
            assert!(events[2].get("toolUseResult").is_none());
            assert!(
                events[2]["message"]["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|block| block["content"] == "fresh")
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.kind, ReplayErrorKind::Trajectory);
            assert!(error.message.contains(if ownership == "mixed" {
                "combines calls from different assistant events"
            } else {
                "lost its owner UUID"
            }));
        }
    }

    fn claude_tool_call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            ordinal: 1,
            call_id: "call-1".into(),
            name: name.into(),
            arguments,
            original_observation: Value::Null,
            original_is_error: false,
            native: Value::Null,
        }
    }

    fn continuation_plan() -> ReplayPlan {
        ReplayPlan {
            agent: AgentKind::ClaudeCode,
            source_path: PathBuf::from("source.jsonl"),
            source_sha256: "sha".into(),
            after_step: 1,
            batches: Vec::new(),
            prefix_model_turns: 1,
            native: json!({
                "events": [{
                    "type": "user",
                    "uuid": "boundary",
                    "message": {
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": "call-1", "content": "ok"}],
                    },
                    "sessionId": "native-session",
                }],
                "boundary_result_index": 0,
                "session_id": "native-session",
            }),
            original_next_action: None,
        }
    }

    fn attachment_event(uuid: &str, parent: &str, attachment: Value) -> Value {
        json!({
            "type": "attachment",
            "uuid": uuid,
            "parentUuid": parent,
            "attachment": attachment,
            "version": "2.1.299",
        })
    }

    #[test]
    fn newer_resume_transport_cleans_without_continue_event() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let mut events = vec![
            plan.native["events"][0].clone(),
            json!({"type": "atis-latch", "atis": "", "sessionId": "native-session"}),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "boundary",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
        ];
        let attachments = [
            (
                "environment",
                json!({"type": "environment", "snapshot": {}}),
            ),
            (
                "model",
                json!({"type": "model", "identity": {}, "text": "You are powered by the model."}),
            ),
            (
                "agent-listing",
                json!({
                    "type": "agent_listing_delta",
                    "addedTypes": [],
                    "addedLines": [],
                    "removedTypes": [],
                    "isInitial": true,
                    "showConcurrencyNote": true,
                }),
            ),
            (
                "skill-listing",
                json!({
                    "type": "skill_listing",
                    "content": "- skill",
                    "names": [],
                    "skillCount": 0,
                    "isInitial": true,
                }),
            ),
            (
                "task-reminder",
                json!({
                    "type": "task_reminder",
                    "content": [{
                        "id": "1",
                        "subject": "task one",
                        "description": "",
                        "status": "pending",
                    }],
                    "itemCount": 1,
                }),
            ),
            (
                "total-tokens",
                json!({"type": "total_tokens_reminder", "text": "<total_tokens>10 tokens left</total_tokens>"}),
            ),
            (
                "session-context",
                json!({"type": "session_context", "context": {}}),
            ),
            ("date", json!({"type": "date", "date": "2026-01-01"})),
            (
                "remote-session-change",
                json!({
                    "type": "remote_session_change",
                    "commit": "commit",
                    "pr": "pr",
                    "sendUserFileHint": false,
                    "managedCommit": false,
                    "managedPr": false,
                }),
            ),
            (
                "prompt-snapshot",
                json!({"type": "prompt_snapshot", "systemPrompt": ["system"]}),
            ),
        ];
        let mut parent = "nonce";
        for (uuid, attachment) in attachments {
            events.push(attachment_event(uuid, parent, attachment));
            parent = uuid;
        }
        events.push(json!({
            "type": "assistant",
            "uuid": "real",
            "parentUuid": parent,
            "isSidechain": false,
            "message": {
                "role": "assistant",
                "stop_reason": "end_turn",
                "content": [{"type": "text", "text": "done"}],
            },
        }));
        events.push(json!({
            "type": "last-prompt",
            "lastPrompt": nonce,
            "leafUuid": "real",
            "sessionId": "native-session",
        }));
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let (cleaned, steps) = clean_claude_continuation(&plan, nonce, &raw, None).unwrap();
        assert_eq!(steps, 1);
        assert!(cleaned.contains("\"uuid\":\"boundary\""));
        assert!(cleaned.contains("\"uuid\":\"real\""));
        assert!(!cleaned.contains(nonce));
        assert!(!cleaned.contains("No response requested."));
    }

    #[test]
    fn legacy_attachment_shapes_clean_without_continue_event() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let events = vec![
            plan.native["events"][0].clone(),
            json!({"type": "atis-latch", "atis": "", "sessionId": "native-session"}),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "boundary",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
            attachment_event(
                "skill-listing",
                "nonce",
                json!({
                    "type": "skill_listing",
                    "content": "- skill",
                    "skillCount": 1,
                    "isInitial": true,
                }),
            ),
            attachment_event(
                "todo-reminder",
                "skill-listing",
                json!({
                    "type": "todo_reminder",
                    "content": [{
                        "content": "fix the bug",
                        "status": "in_progress",
                        "activeForm": "fixing the bug",
                    }],
                    "itemCount": 1,
                }),
            ),
            json!({
                "type": "assistant",
                "uuid": "real",
                "parentUuid": "todo-reminder",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
            json!({
                "type": "last-prompt",
                "lastPrompt": nonce,
                "leafUuid": "real",
                "sessionId": "native-session",
            }),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let (cleaned, steps) = clean_claude_continuation(&plan, nonce, &raw, None).unwrap();
        assert_eq!(steps, 1);
        assert!(cleaned.contains("\"uuid\":\"boundary\""));
        assert!(cleaned.contains("\"uuid\":\"real\""));
        assert!(!cleaned.contains(nonce));
        assert!(!cleaned.contains("fix the bug"));
        assert!(!cleaned.contains("skill_listing"));
        assert!(!cleaned.contains("- skill"));
    }

    #[test]
    fn legacy_continue_envelope_cleans_with_string_reminders() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let events = vec![
            plan.native["events"][0].clone(),
            json!({"type": "atis-latch", "atis": "", "sessionId": "native-session"}),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "user",
                "uuid": "continue",
                "parentUuid": "boundary",
                "isMeta": true,
                "message": {"role": "user", "content": "Continue from where you left off."},
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "continue",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
            attachment_event(
                "todo-reminder",
                "nonce",
                json!({
                    "type": "todo_reminder",
                    "content": ["fix the bug"],
                    "itemCount": 1,
                }),
            ),
            json!({
                "type": "assistant",
                "uuid": "real",
                "parentUuid": "todo-reminder",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
            json!({
                "type": "last-prompt",
                "lastPrompt": nonce,
                "leafUuid": "real",
                "sessionId": "native-session",
            }),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let (cleaned, steps) = clean_claude_continuation(&plan, nonce, &raw, None).unwrap();
        assert_eq!(steps, 1);
        assert!(cleaned.contains("\"uuid\":\"boundary\""));
        assert!(cleaned.contains("\"uuid\":\"real\""));
        assert!(!cleaned.contains("Continue from where you left off."));
        assert!(!cleaned.contains("fix the bug"));
    }

    #[test]
    fn claude_session_artifacts_keep_prompt_out_of_reconstructed_prefix() {
        let canonical = format!("{}\n", continuation_plan().native["events"][0]);
        let (reconstructed, native) = claude_session_artifacts(
            &canonical,
            ReplayMode::ReplayAndContinue,
            Some("Diagnostic hint: check the service."),
        )
        .unwrap();
        assert!(!reconstructed.contains("pvisorBoundaryPrompt"));
        assert_eq!(native.matches("pvisorBoundaryPrompt").count(), 1);

        let (reconstructed, native) =
            claude_session_artifacts(&canonical, ReplayMode::ReplayOnly, Some("ignored")).unwrap();
        assert!(!reconstructed.contains("pvisorBoundaryPrompt"));
        assert!(!native.contains("pvisorBoundaryPrompt"));
    }

    #[test]
    fn boundary_prompt_is_written_to_native_session_but_not_canonical_messages() {
        let canonical = [
            json!({
                "type": "user",
                "uuid": "root",
                "parentUuid": null,
                "sessionId": "native-session",
                "version": "2.1.220",
                "message": {"role": "user", "content": "task"},
            }),
            json!({
                "type": "assistant",
                "uuid": "assistant-1",
                "parentUuid": "root",
                "sessionId": "native-session",
                "version": "2.1.220",
                "message": {
                    "id": "message-1",
                    "role": "assistant",
                    "stop_reason": "tool_use",
                    "content": [{
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "Bash",
                        "input": {},
                    }],
                },
            }),
            json!({
                "type": "user",
                "uuid": "boundary",
                "parentUuid": "assistant-1",
                "sourceToolAssistantUUID": "assistant-1",
                "sessionId": "native-session",
                "version": "2.1.220",
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "call-1",
                        "content": "ok",
                    }],
                },
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";
        let prompt = "Diagnostic hint: check the service before editing.";
        let augmented = append_claude_boundary_prompt(&canonical, prompt).unwrap();
        let events = augmented
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(events.len(), 4);
        assert_eq!(events[3]["pvisorBoundaryPrompt"], true);
        assert_eq!(events[3]["parentUuid"], "boundary");
        assert_eq!(events[3]["message"]["content"], prompt);

        let base_messages = claude_canonical_messages(&canonical).unwrap();
        assert_eq!(
            base_messages,
            claude_canonical_messages(&augmented).unwrap()
        );
        let manifest = ResumeTransportManifest::create(
            "native-session",
            vec!["call-1".into()],
            base_messages,
            "__SANDBOX_PLAYBACK_TEST_NONCE_0123456789__".into(),
        )
        .unwrap();
        assert_eq!(manifest.canonical_message_count, 3);
    }

    #[test]
    fn unknown_resume_preamble_and_attachment_are_rejected() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let events = [
            plan.native["events"][0].clone(),
            json!({"type": "mystery", "sessionId": "native-session"}),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "boundary",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
            json!({
                "type": "assistant",
                "uuid": "real",
                "parentUuid": "nonce",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
            json!({
                "type": "last-prompt",
                "lastPrompt": nonce,
                "leafUuid": "real",
                "sessionId": "native-session",
            }),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let error = clean_claude_continuation(&plan, nonce, &raw, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected event in Claude resume preamble")
        );
        assert!(!valid_claude_resume_attachment(&json!({"type": "mystery"})));
        for kind in ["task_reminder", "todo_reminder"] {
            assert!(valid_claude_resume_attachment(
                &json!({"type": kind, "content": [], "itemCount": 0})
            ));
            assert!(
                !valid_claude_resume_attachment(
                    &json!({"type": kind, "content": ["legacy"], "itemCount": 0})
                ),
                "{kind} itemCount must match content length"
            );
            assert!(
                !valid_claude_resume_attachment(
                    &json!({"type": kind, "content": [7], "itemCount": 1})
                ),
                "{kind} entries must be strings or objects"
            );
        }
        assert!(valid_claude_resume_attachment(&json!({
            "type": "task_reminder",
            "content": ["legacy string entry"],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "task_reminder",
            "content": [""],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "todo_reminder",
            "content": [" \n\t "],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "todo_reminder",
            "content": [{"content": "", "status": "pending"}],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "task_reminder",
            "content": [{"id": "1", "subject": "  ", "status": "pending"}],
            "itemCount": 1,
        })));
        assert!(valid_claude_resume_attachment(&json!({
            "type": "task_reminder",
            "content": [{
                "id": "1",
                "subject": "task",
                "description": "details",
                "status": "in_progress",
                "blocks": [],
                "blockedBy": [],
            }],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "task_reminder",
            "content": [{"id": "1", "subject": "task"}],
            "itemCount": 1,
        })));
        assert!(valid_claude_resume_attachment(&json!({
            "type": "todo_reminder",
            "content": [{
                "content": "fix the bug",
                "status": "in_progress",
                "activeForm": "fixing the bug",
            }],
            "itemCount": 1,
        })));
        assert!(!valid_claude_resume_attachment(&json!({
            "type": "todo_reminder",
            "content": [{"content": "fix the bug"}],
            "itemCount": 1,
        })));
        assert!(valid_claude_resume_attachment(&json!({
            "type": "skill_listing",
            "content": "- skill",
            "isInitial": true,
            "skillCount": 1,
        })));
        assert!(valid_claude_resume_preamble(
            &json!({"type": "atis-latch", "sessionId": "native-session", "atis": ""}),
            "native-session"
        ));
        assert!(!valid_claude_resume_preamble(
            &json!({"type": "atis-latch", "sessionId": "other", "atis": ""}),
            "native-session"
        ));
        assert!(!valid_claude_resume_preamble(
            &json!({"type": "atis-latch", "sessionId": "native-session", "atis": "", "uuid": "x"}),
            "native-session"
        ));
        assert!(valid_claude_resume_preamble(
            &json!({
                "type": "atis-latch",
                "sessionId": "native-session",
                "atis": "",
                "uuid": null,
                "parentUuid": null,
                "message": null,
            }),
            "native-session"
        ));
        assert!(!valid_claude_resume_preamble(
            &json!({"type": "atis-latch", "sessionId": "native-session", "atis": 1}),
            "native-session"
        ));
    }

    #[test]
    fn unknown_resume_attachment_fails_native_cleanup() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let events = [
            plan.native["events"][0].clone(),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "boundary",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
            attachment_event("mystery-attachment", "nonce", json!({"type": "mystery"})),
            json!({
                "type": "assistant",
                "uuid": "real",
                "parentUuid": "mystery-attachment",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
            json!({
                "type": "last-prompt",
                "lastPrompt": nonce,
                "leafUuid": "real",
                "sessionId": "native-session",
            }),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let error = clean_claude_continuation(&plan, nonce, &raw, None).unwrap_err();
        assert!(error.to_string().contains("unexpected attachment"));
    }

    #[test]
    fn newer_resume_transport_preserves_native_boundary_prompt() {
        let plan = continuation_plan();
        let nonce = "resume-nonce";
        let prompt = "Diagnostic hint: check the service before editing.";
        let events = vec![
            json!({
                "type": "user",
                "uuid": "old-boundary-prompt",
                "parentUuid": null,
                "message": {"role": "user", "content": "previous prompt"},
                "pvisorBoundaryPrompt": true,
            }),
            plan.native["events"][0].clone(),
            json!({
                "type": "user",
                "uuid": "boundary-prompt",
                "parentUuid": "boundary",
                "message": {"role": "user", "content": prompt},
                "pvisorBoundaryPrompt": true,
            }),
            json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "sessionId": "native-session",
                "content": nonce,
            }),
            json!({
                "type": "queue-operation",
                "operation": "dequeue",
                "sessionId": "native-session",
            }),
            json!({
                "type": "assistant",
                "uuid": "no-response",
                "parentUuid": "boundary-prompt",
                "message": {"role": "assistant", "content": "No response requested."},
            }),
            json!({
                "type": "user",
                "uuid": "nonce",
                "parentUuid": "no-response",
                "message": {"role": "user", "content": nonce},
            }),
            attachment_event(
                "skill-listing",
                "nonce",
                json!({
                    "type": "skill_listing",
                    "content": "- skill",
                    "names": [],
                    "skillCount": 0,
                    "isInitial": true,
                }),
            ),
            json!({
                "type": "assistant",
                "uuid": "real",
                "parentUuid": "skill-listing",
                "isSidechain": false,
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "done"}],
                },
            }),
            json!({
                "type": "last-prompt",
                "lastPrompt": nonce,
                "leafUuid": "real",
                "sessionId": "native-session",
            }),
        ];
        let raw = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";

        let (cleaned, steps) = clean_claude_continuation(&plan, nonce, &raw, Some(prompt)).unwrap();
        assert_eq!(steps, 1);
        assert!(cleaned.contains("\"uuid\":\"boundary-prompt\""));
        assert!(cleaned.contains(prompt));
        assert!(!cleaned.contains(nonce));
    }

    #[test]
    fn claude_max_turn_exit_requires_exact_terminal_result() {
        let event = json!({
            "type": "result",
            "subtype": "error_max_turns",
            "terminal_reason": "max_turns",
            "num_turns": 2,
        })
        .to_string();
        assert!(expected_claude_max_turn_exit(event.as_bytes(), Some(1)));
        assert!(!expected_claude_max_turn_exit(event.as_bytes(), None));
        assert!(!expected_claude_max_turn_exit(event.as_bytes(), Some(2)));

        let wrong_terminal = json!({
            "type": "result",
            "subtype": "error_max_turns",
            "terminal_reason": "other",
            "num_turns": 2,
        })
        .to_string();
        assert!(!expected_claude_max_turn_exit(
            wrong_terminal.as_bytes(),
            Some(1)
        ));

        let trailing_json = format!("{event}\n{}", json!({"type": "assistant"}));
        assert!(!expected_claude_max_turn_exit(
            trailing_json.as_bytes(),
            Some(1)
        ));
        let trailing_noise = format!("{event}\nnot-json");
        assert!(expected_claude_max_turn_exit(
            trailing_noise.as_bytes(),
            Some(1)
        ));
    }

    #[test]
    fn claude_input_validation_errors_are_replayed_without_execution() {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call("Read", json!({}));
        call.original_observation = json!("<tool_use_error>file_path is missing</tool_use_error>");
        call.original_is_error = true;

        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();
        assert!(observation.is_error);
        assert_eq!(observation.content, call.original_observation);
        assert_eq!(
            observation.metadata.get("opaque_source_observation"),
            Some(&json!("stale_source_observation"))
        );
    }

    #[test]
    fn claude_read_only_explore_agent_is_marked_opaque() {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call(
            "Agent",
            json!({
                "description": "Inspect code",
                "prompt": "Find the relevant files",
                "subagent_type": "Explore",
            }),
        );
        call.original_observation = json!([{
            "type": "text",
            "text": "Async agent launched successfully.",
        }]);

        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();
        assert!(!observation.is_error);
        assert_eq!(observation.content, call.original_observation);
        assert_eq!(
            observation.metadata.get("opaque_source_observation"),
            Some(&json!("stale_source_observation"))
        );
    }

    #[test]
    fn claude_read_only_task_output_is_marked_opaque() {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call(
            "TaskOutput",
            json!({
                "task_id": "a7e5a5bf351a66db5",
                "block": true,
                "timeout": 120000,
            }),
        );
        call.original_observation = json!([{
            "type": "text",
            "text": "Explore agent result",
        }]);

        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();
        assert!(!observation.is_error);
        assert_eq!(observation.content, call.original_observation);
        assert_eq!(
            observation.metadata.get("opaque_source_observation"),
            Some(&json!("stale_source_observation"))
        );
    }

    #[test]
    fn stale_observations_fail_closed_by_default() {
        for call in [
            claude_tool_call(
                "Agent",
                json!({
                    "description": "Inspect code",
                    "prompt": "Find files",
                    "subagent_type": "Explore",
                }),
            ),
            claude_tool_call(
                "Agent",
                json!({
                    "description": "Run a subagent",
                    "prompt": "Fix the task",
                    "subagent_type": "general-purpose",
                }),
            ),
            claude_tool_call("TaskOutput", json!({"task_id": "task-1"})),
            claude_tool_call("TaskCreate", json!({"subject": "work"})),
            claude_tool_call("TaskStop", json!({"task_id": "task-1"})),
            claude_tool_call("TodoWrite", json!({"todos": []})),
            claude_tool_call(
                "WebFetch",
                json!({"url": "https://example.com", "prompt": "summarize"}),
            ),
            claude_tool_call("WebSearch", json!({"query": "pvisor replay"})),
        ] {
            let error = validate_claude_tool_policy(&call, false).unwrap_err();
            assert!(error.to_string().contains("--allow-stale-observations"));
        }

        let find = claude_tool_call("Find", json!({"pattern": "*.rs"}));
        assert!(validate_claude_tool_policy(&find, true).is_err());
    }

    #[test]
    fn stale_observations_are_explicitly_degraded() {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call("TaskOutput", json!({"task_id": "task-1"}));
        call.original_observation = json!("source observation");

        validate_claude_tool_policy(&call, true).unwrap();
        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();

        assert_eq!(observation.content, call.original_observation);
        assert_eq!(
            observation.metadata.get("degradation_reason"),
            Some(&json!("stale_source_observation"))
        );
        assert_eq!(
            observation.metadata.get("source_call_id"),
            Some(&json!(call.call_id))
        );
    }

    #[rstest::rstest]
    #[case::task_create(
        "TaskCreate",
        json!({"subject": "work"}),
        "stale_task_state"
    )]
    #[case::task_stop(
        "TaskStop",
        json!({"task_id": "task-1"}),
        "stale_task_state"
    )]
    #[case::task_update(
        "TaskUpdate",
        json!({"task_id": "task-1"}),
        "stale_task_state"
    )]
    #[case::todo_write(
        "TodoWrite",
        json!({"todos": []}),
        "stale_task_state"
    )]
    #[case::web_fetch(
        "WebFetch",
        json!({"url": "https://example.com", "prompt": "summarize"}),
        "stale_source_observation"
    )]
    #[case::web_search(
        "WebSearch",
        json!({"query": "pvisor replay"}),
        "stale_source_observation"
    )]
    fn stale_network_and_task_tools_reuse_source_observation(
        #[case] name: &str,
        #[case] arguments: Value,
        #[case] reason: &str,
    ) {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call(name, arguments);
        call.original_observation = json!("source observation");

        validate_claude_tool_policy(&call, true).unwrap();
        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();

        assert_eq!(observation.content, call.original_observation);
        assert!(!observation.is_error);
        assert_eq!(observation.return_code, Some(0));
        assert_eq!(
            observation.metadata.get("degradation_reason"),
            Some(&json!(reason))
        );
        assert_eq!(
            observation.metadata.get("source_call_id"),
            Some(&json!(call.call_id))
        );
    }

    #[test]
    fn non_explore_agent_requires_stale_opt_in() {
        let workspace = tempfile::tempdir().unwrap();
        let mut call = claude_tool_call(
            "Agent",
            json!({
                "description": "Inspect code",
                "prompt": "Find files",
                "subagent_type": "general-purpose",
            }),
        );
        let error = validate_claude_tool_policy(&call, false).unwrap_err();
        assert!(error.to_string().contains("--allow-stale-observations"));

        call.original_observation = json!("subagent result");
        validate_claude_tool_policy(&call, true).unwrap();
        let observation =
            execute_claude_tool_with_policy(&call, workspace.path(), true, None).unwrap();
        assert_eq!(observation.content, call.original_observation);
        assert_eq!(
            observation.metadata.get("degradation_reason"),
            Some(&json!("stale_agent_side_effects"))
        );
    }

    #[test]
    fn prepare_only_executes_no_historical_tool() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let state = temporary.path().join("state");
        let output = temporary.path().join("output");
        let trajectory = temporary.path().join("trajectory.jsonl");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(output.join("native")).unwrap();
        let marker = workspace.join("must-not-exist");
        let events = [
            json!({
                "type": "assistant", "uuid": "assistant-1", "parentUuid": null,
                "sessionId": "session", "version": "2.1.220",
                "message": {"id": "message-1", "stop_reason": "tool_use", "content": [{
                    "type": "tool_use", "id": "tool-1", "name": "Bash",
                    "input": {"command": format!("touch {}", marker.display())}
                }]}
            }),
            json!({
                "type": "user", "uuid": "result-1", "parentUuid": "assistant-1",
                "sourceToolAssistantUUID": "assistant-1", "sessionId": "session",
                "version": "2.1.220", "message": {"content": [{
                    "type": "tool_result", "tool_use_id": "tool-1", "content": "old"
                }]}
            }),
            json!({
                "type": "assistant", "uuid": "assistant-2", "parentUuid": "result-1",
                "sessionId": "session", "version": "2.1.220",
                "message": {"id": "message-2", "stop_reason": "end_turn", "content": [{
                    "type": "text", "text": "next"
                }]}
            }),
        ];
        fs::write(
            &trajectory,
            events
                .iter()
                .map(|event| serde_json::to_string(event).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let request = PlaybackRequest {
            agent: AgentKind::ClaudeCode,
            trajectory,
            after_step: 1,
            workspace,
            state_dir: state.clone(),
            output_dir: output.clone(),
            agent_entrypoint: None,
            agent_runtime: None,
            disallowed_tools: Vec::new(),
            trajectory_assets: None,
            session_id: None,
            max_steps: None,
            mode: ReplayMode::PrepareOnly,
            allow_stale_observations: false,
            run_id: Some("test".into()),
            disable_thinking: false,
            boundary_user_prompt: None,
        };
        let plan = build_plan(&request).unwrap();
        let mut journal = Journal::open(&state).unwrap();
        let context = RunContext {
            request: &request,
            state_dir: &state,
            output_dir: &output,
            launch: None,
            session_id: "session",
            nonce: "nonce",
        };

        let outcome = run(&plan, &context, &mut journal).unwrap();

        assert_eq!(outcome.status, "prepared");
        assert!(outcome.observations.is_empty());
        assert!(!marker.exists());
    }

    #[test]
    fn claude_read_directory_and_missing_nested_path_are_tool_errors() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join("directory")).unwrap();

        for file_path in ["directory", "missing/nested/file.txt"] {
            let observation = execute_claude_tool_with_policy(
                &claude_tool_call("Read", json!({"file_path": file_path})),
                workspace.path(),
                false,
                None,
            )
            .unwrap();
            assert!(observation.is_error);
            assert_eq!(observation.return_code, Some(1));
            assert!(
                observation
                    .content
                    .as_str()
                    .unwrap()
                    .contains("Read failed")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_read_fifo_without_a_writer_returns_a_tool_error_promptly() {
        use std::os::unix::ffi::OsStrExt;

        let workspace = tempfile::tempdir().unwrap();
        let fifo = workspace.path().join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = execute_claude_tool_with_policy(
                &claude_tool_call("Read", json!({"file_path": "fifo"})),
                workspace.path(),
                false,
                None,
            );
            sender.send(result).unwrap();
        });
        let observation = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("Read must reject a FIFO without waiting for a writer")
            .unwrap();
        thread.join().unwrap();
        assert!(observation.is_error);
        assert_eq!(observation.return_code, Some(1));
        assert!(
            observation
                .content
                .as_str()
                .unwrap()
                .contains("regular file")
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_read_preserves_ranges_and_workspace_internal_symlinks() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("source"), "first\r\nsecond\nthird\n").unwrap();
        std::os::unix::fs::symlink("source", workspace.path().join("link")).unwrap();
        for (offset, limit, expected) in [(2, 2, "second\nthird"), (1, 0, ""), (u64::MAX, 1, "")] {
            let observation = execute_claude_tool_with_policy(
                &claude_tool_call(
                    "Read",
                    json!({"file_path": "link", "offset": offset, "limit": limit}),
                ),
                workspace.path(),
                false,
                None,
            )
            .unwrap();
            assert_eq!(observation.content, json!(expected));
            assert!(!observation.is_error);
            assert!(!observation.truncated);
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_read_reports_scan_truncation_but_not_a_completed_small_range() {
        use std::io::Write;

        let workspace = tempfile::tempdir().unwrap();
        let mut file = fs::File::create(workspace.path().join("large")).unwrap();
        file.write_all(b"first\n").unwrap();
        file.set_len(MAX_READ_SCAN_BYTES as u64 + 1).unwrap();
        let read = |offset, limit| {
            execute_claude_tool_with_policy(
                &claude_tool_call(
                    "Read",
                    json!({"file_path": "large", "offset": offset, "limit": limit}),
                ),
                workspace.path(),
                false,
                None,
            )
            .unwrap()
        };
        let complete = read(1, 1);
        assert_eq!(complete.content, json!("first"));
        assert!(!complete.truncated);
        let beyond_scan = read(u64::MAX, 1);
        assert!(beyond_scan.truncated);
        assert_eq!(beyond_scan.content, json!(READ_TRUNCATION_NOTICE));
        assert!(!beyond_scan.is_error);
    }

    #[test]
    fn claude_read_line_budget_is_visible_and_explicit_ranges_stay_exact() {
        let bytes = (0..MAX_READ_OUTPUT_LINES + 1)
            .map(|index| format!("line {index}\n"))
            .collect::<String>()
            .into_bytes();
        let input = || BoundedFileRead {
            bytes: bytes.clone(),
            truncated: false,
        };
        let (content, truncated) = format_read_output(input(), 1, u64::MAX);
        assert!(truncated);
        assert!(content.ends_with(READ_TRUNCATION_NOTICE));
        assert_eq!(content.lines().count(), MAX_READ_OUTPUT_LINES + 1);
        assert!(!content.contains("line 2000\n"));
        let (content, truncated) = format_read_output(input(), 2, 2);
        assert_eq!(content, "line 1\nline 2");
        assert!(!truncated);
    }

    #[test]
    fn claude_read_single_line_and_lossy_utf8_stay_within_the_byte_budget() {
        for bytes in [
            "界".repeat(MAX_TOOL_OUTPUT_BYTES / 3 + 100).into_bytes(),
            vec![0xff; MAX_TOOL_OUTPUT_BYTES / 3 + 100],
        ] {
            let (content, truncated) = format_read_output(
                BoundedFileRead {
                    bytes,
                    truncated: false,
                },
                1,
                1,
            );
            assert!(truncated);
            assert!(content.len() <= MAX_TOOL_OUTPUT_BYTES);
            assert!(content.ends_with(READ_TRUNCATION_NOTICE));
            assert_eq!(content.lines().count(), 2);
        }
    }

    #[test]
    fn claude_grep_accepts_search_and_files_aliases() {
        let workspace = tempfile::tempdir().unwrap();
        let source = workspace.path().join("source.txt");
        fs::write(&source, "first\nneedle here\nlast\n").unwrap();
        let observation = execute_claude_tool_with_policy(
            &claude_tool_call("Grep", json!({"search": "needle", "files": source})),
            workspace.path(),
            false,
            None,
        )
        .unwrap();
        assert!(!observation.is_error);
        let content = observation.content.as_str().unwrap();
        assert!(content.contains("needle here"));
        assert!(!content.contains(":1:first"));
        assert!(!content.contains(":3:last"));
    }

    #[test]
    fn claude_grep_rejects_an_empty_pattern() {
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("source.txt"), "content").unwrap();
        let observation = execute_claude_tool_with_policy(
            &claude_tool_call("Grep", json!({"pattern": ""})),
            workspace.path(),
            false,
            None,
        )
        .unwrap();
        assert!(observation.is_error);
        assert_eq!(observation.return_code, Some(1));
        assert!(
            observation
                .content
                .as_str()
                .unwrap()
                .contains("missing or empty")
        );
    }

    #[test]
    fn claude_fixture_builds_one_complete_batch() {
        let request = PlaybackRequest {
            agent: AgentKind::ClaudeCode,
            trajectory: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/claude_bash_one_step.jsonl"),
            after_step: 1,
            workspace: PathBuf::from("/tmp"),
            state_dir: PathBuf::from("/tmp/state"),
            output_dir: PathBuf::from("/tmp/output"),
            agent_entrypoint: None,
            agent_runtime: None,
            disallowed_tools: Vec::new(),
            trajectory_assets: None,
            session_id: None,
            max_steps: None,
            mode: ReplayMode::PrepareOnly,
            allow_stale_observations: false,
            run_id: Some("test".into()),
            disable_thinking: false,
            boundary_user_prompt: None,
        };
        if !request.trajectory.exists() {
            return;
        }
        let plan = build_plan(&request).unwrap();
        assert_eq!(plan.agent, AgentKind::ClaudeCode);
        assert_eq!(plan.batches.len(), 1);
        assert_eq!(plan.batches[0].tool_calls[0].name, "Bash");
        let replacements = BTreeMap::from([(
            "tool-1".to_owned(),
            FreshObservation {
                call_id: "tool-1".into(),
                content: json!("fresh observation"),
                is_error: false,
                return_code: Some(0),
                duration_ms: 1,
                truncated: false,
                metadata: BTreeMap::new(),
            },
        )]);
        let rebuilt = rebuild_claude(&plan, &replacements).unwrap();
        let canonical_messages = claude_canonical_messages(&rebuilt).unwrap();
        assert_eq!(canonical_messages.len(), 3);
        assert_eq!(
            canonical_messages[2]["content"][0]["content"],
            "fresh observation"
        );
        let manifest = ResumeTransportManifest::create(
            "session-1",
            vec!["tool-1".into()],
            canonical_messages,
            "__PVISOR_NATIVE_REPLAY_0123456789abcdef__".into(),
        )
        .unwrap();
        assert_eq!(manifest.canonical_message_count, 3);
        assert_eq!(manifest.boundary_observation_sha256.len(), 1);
    }

    #[test]
    fn claude_groups_interleaved_stream_fragments_into_one_logical_batch() {
        let temp = tempfile::tempdir().unwrap();
        let trajectory = temp.path().join("trajectory.jsonl");
        let events = [
            json!({
                "type":"assistant", "uuid":"assistant-1", "parentUuid":null,
                "sessionId":"session", "version":"2.1.220",
                "message":{"id":"message-1","stop_reason":null,"content":[
                    {"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"true"}}
                ]}
            }),
            json!({
                "type":"user", "uuid":"result-1", "parentUuid":"assistant-1",
                "sourceToolAssistantUUID":"assistant-1",
                "sessionId":"session", "version":"2.1.220",
                "message":{"content":[
                    {"type":"tool_result","tool_use_id":"tool-1","content":"old-1"}
                ]}
            }),
            json!({
                "type":"assistant", "uuid":"assistant-2", "parentUuid":"result-1",
                "sessionId":"session", "version":"2.1.220",
                "message":{"id":"message-1","stop_reason":"tool_use","content":[
                    {"type":"tool_use","id":"tool-2","name":"Bash","input":{"command":"true"}}
                ]}
            }),
            json!({
                "type":"user", "uuid":"result-2", "parentUuid":"assistant-2",
                "sourceToolAssistantUUID":"assistant-2",
                "sessionId":"session", "version":"2.1.220",
                "message":{"content":[
                    {"type":"tool_result","tool_use_id":"tool-2","content":"old-2"}
                ]}
            }),
            json!({
                "type":"assistant", "uuid":"assistant-next", "parentUuid":"result-2",
                "sessionId":"session", "version":"2.1.220",
                "message":{"id":"message-2","stop_reason":"end_turn","content":[
                    {"type":"text","text":"next"}
                ]}
            }),
        ];
        fs::write(
            &trajectory,
            events
                .iter()
                .map(|event| serde_json::to_string(event).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        let request = PlaybackRequest {
            agent: AgentKind::ClaudeCode,
            trajectory,
            after_step: 1,
            workspace: PathBuf::from("/tmp"),
            state_dir: PathBuf::from("/tmp/state"),
            output_dir: PathBuf::from("/tmp/output"),
            agent_entrypoint: None,
            agent_runtime: None,
            disallowed_tools: Vec::new(),
            trajectory_assets: None,
            session_id: None,
            max_steps: None,
            mode: ReplayMode::PrepareOnly,
            allow_stale_observations: false,
            run_id: Some("test".into()),
            disable_thinking: false,
            boundary_user_prompt: None,
        };
        let plan = build_plan(&request).unwrap();
        assert_eq!(plan.agent, AgentKind::ClaudeCode);
        assert_eq!(plan.batches.len(), 1);
        assert_eq!(plan.batches[0].tool_calls.len(), 2);
        assert_eq!(
            claude_boundary_tool_use_ids(&plan),
            vec!["tool-1".to_owned(), "tool-2".to_owned()]
        );
        assert_eq!(plan.native["boundary_result_index"], 3);
        assert_eq!(plan.original_next_action.as_ref().unwrap()["text"], "next");
        assert_eq!(plan.original_next_action.as_ref().unwrap()["reasoning"], "");

        let replacements = plan
            .calls()
            .map(|call| {
                (
                    call.call_id.clone(),
                    FreshObservation {
                        call_id: call.call_id.clone(),
                        content: Value::String(format!("fresh-{}", call.call_id)),
                        is_error: false,
                        return_code: Some(0),
                        duration_ms: 1,
                        truncated: false,
                        metadata: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let rebuilt = rebuild_claude(&plan, &replacements).unwrap();
        let rebuilt: Vec<Value> = rebuilt
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rebuilt.last().unwrap()["uuid"], "result-2");
        assert_eq!(rebuilt.len(), 4);
    }

    #[test]
    fn bash_timeout_kills_the_historical_process_group() {
        let workspace = tempfile::tempdir().unwrap();
        let log = workspace.path().join("bash.log");
        let started = Instant::now();
        let (content, is_error, return_code, truncated) = run_bash(
            "printf '%s\\n' \"$$\"; exec /bin/sleep 5",
            workspace.path(),
            Duration::from_millis(50),
            &log,
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Bash timeout took {:?}: {content}",
            started.elapsed()
        );
        assert!(is_error);
        assert_eq!(return_code, Some(124));
        assert!(content.contains("timed out"));
        assert!(!truncated);
        let pid = content
            .lines()
            .find_map(|line| line.parse::<i32>().ok())
            .expect("Bash reached the sleeping workload");
        assert_eq!(unsafe { libc::kill(-pid, 0) }, -1, "process group survived");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn bash_reports_truncation_and_background_cleanup() {
        let workspace = tempfile::tempdir().unwrap();
        let large_log = workspace.path().join("large.log");
        // Truncation is an output contract, not a two-second throughput
        // benchmark on loaded CI hosts. A finite writer also avoids a SIGPIPE
        // producer racing process-group cleanup after a pipeline completes.
        let (content, is_error, return_code, truncated) = run_bash(
            "dd if=/dev/zero bs=1024 count=6144 2>/dev/null",
            workspace.path(),
            Duration::from_secs(30),
            &large_log,
        )
        .unwrap();
        assert_eq!(return_code, Some(0), "Bash output command failed");
        assert!(!is_error, "output command failed or required cleanup");
        assert!(truncated);
        assert!(
            content
                .contains("[output truncated by pvisor replay; full output is in the process log]")
        );
        assert_eq!(
            std::fs::metadata(&large_log).unwrap().len(),
            6 * 1024 * 1024
        );

        let background_log = workspace.path().join("background.log");
        let (content, is_error, _, _) = run_bash(
            "sleep 30 &",
            workspace.path(),
            Duration::from_secs(2),
            &background_log,
        )
        .unwrap();
        assert!(is_error);
        assert!(content.contains("background descendants were terminated"));
    }

    #[test]
    fn wildcard_supports_recursive_style_patterns() {
        assert!(wildcard_match("**/*.rs", "src/lib.rs"));
        assert!(!wildcard_match("*.toml", "src/lib.rs"));
    }
}
