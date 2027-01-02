//! Final Responses-stream adaptation before bytes reach the client.

use super::{
    codex_contract::codex_workspace::WorkspaceHandoff,
    codex_handoff,
    codex_message_phase::{ActivityPhaseStream, EmptyMessageStream, empty_assistant_message},
    image_generation, image_inputs,
    reasoning_wrapper::{self, WrapperState},
    replay,
    responses_fragments::Rejoiner,
    responses_terminal::{self, CompletionState, ItemCapOutcome},
    responses_transcript::TranscriptStream,
    web_search_native::{
        self, ChunkOutcome, ProviderHiddenWebSearchStreamAdapter, RawToolCallTextFilter,
    },
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

fn is_tool_call(item: &Value) -> bool {
    responses_terminal::is_tool_call(item)
}

fn response_assistant_text(item: &Value) -> String {
    if let Some(text) = item["content"].as_str() {
        return text.to_owned();
    }
    let Some(parts) = item["content"].as_array() else {
        return String::new();
    };
    let mut texts = Vec::new();
    for part in parts {
        if !part.is_object() {
            continue;
        }
        let text = part["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .or_else(|| part["output_text"].as_str().filter(|text| !text.is_empty()));
        if let Some(text) = text {
            texts.push(text);
        }
    }
    texts.join("\n")
}

enum LifecycleBuffer {
    Pass(Value),
    Hold,
    Release(Vec<Value>),
}

fn reasoning_summary_part_added_event(item_id: &str, output_index: &Value) -> Value {
    serde_json::json!({
        "type": "response.reasoning_summary_part.added",
        "item_id": item_id,
        "output_index": output_index,
        "summary_index": 0,
        "part": {"type": "summary_text", "text": ""},
    })
}

fn reasoning_summary_text_event(
    item_id: &str,
    output_index: &Value,
    kind: &str,
    text: &str,
) -> Value {
    let mut event = serde_json::json!({
        "type": format!("response.reasoning_summary_text.{kind}"),
        "item_id": item_id,
        "output_index": output_index,
        "summary_index": 0,
    });
    if kind == "delta" {
        event["delta"] = text.into();
    } else {
        event["text"] = text.into();
    }
    event
}

fn reasoning_summary_part_done_event(item_id: &str, output_index: &Value, text: &str) -> Value {
    serde_json::json!({
        "type": "response.reasoning_summary_part.done",
        "item_id": item_id,
        "output_index": output_index,
        "summary_index": 0,
        "part": {"type": "summary_text", "text": text},
    })
}

/// Port of the original ReasoningSummaryDelivery: give each reasoning item
/// one readable summary channel, mirroring raw reasoning deltas only when the
/// request asked to see thinking.
struct ReasoningSummaryDelivery {
    allowed: bool,
    pending_summary: HashMap<String, Vec<Value>>,
    pending_raw: HashMap<String, String>,
    native: HashSet<String>,
    texts: HashMap<String, String>,
    closed: HashSet<String>,
}

impl ReasoningSummaryDelivery {
    fn new(allowed: bool) -> Self {
        Self {
            allowed,
            pending_summary: HashMap::new(),
            pending_raw: HashMap::new(),
            native: HashSet::new(),
            texts: HashMap::new(),
            closed: HashSet::new(),
        }
    }

    fn close(&mut self, item_id: &str, output_index: &Value) -> Vec<Value> {
        if !self.texts.contains_key(item_id) || self.closed.contains(item_id) {
            return Vec::new();
        }
        self.closed.insert(item_id.to_owned());
        let text = self.texts.get(item_id).cloned().unwrap_or_default();
        vec![
            reasoning_summary_text_event(item_id, output_index, "done", &text),
            reasoning_summary_part_done_event(item_id, output_index, &text),
        ]
    }

    fn finish_item(&mut self, item: &mut Value) {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            return;
        }
        let item_id = item.get("id").and_then(Value::as_str).map(str::to_owned);
        if let Some(item_id) = &item_id
            && let Some(text) = self.texts.get(item_id).cloned()
            && !text.is_empty()
        {
            item["summary"] = serde_json::json!([{"type": "summary_text", "text": text}]);
            return;
        }
        let summary = item.get("summary").cloned().unwrap_or(Value::Null);
        if summary.as_array().is_some_and(|summary| {
            summary.iter().any(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
            })
        }) {
            return;
        }
        let raw_parts: Vec<Value> = item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("reasoning_text"))
            .filter(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
            })
            .map(|part| serde_json::json!({"type": "summary_text", "text": part["text"].clone()}))
            .collect();
        let summary = if item_id
            .as_deref()
            .is_some_and(|id| self.native.contains(id))
        {
            Vec::new()
        } else {
            raw_parts
        };
        item["summary"] = Value::Array(summary);
    }

    fn feed(&mut self, mut chunk: Value) -> Vec<Value> {
        let kind = chunk
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let item_id = chunk
            .get("item_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let output_index = chunk.get("output_index").cloned().unwrap_or(Value::Null);

        if kind == "response.reasoning_text.delta" {
            if !self.allowed
                || item_id.is_none()
                || item_id
                    .as_deref()
                    .is_some_and(|id| self.native.contains(id))
                || item_id
                    .as_deref()
                    .is_some_and(|id| self.closed.contains(id))
            {
                return Vec::new();
            }
            let item_id = item_id.unwrap();
            let Some(mut text) = chunk
                .get("delta")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
            else {
                return Vec::new();
            };
            let mut opening = Vec::new();
            if !self.texts.contains_key(&item_id) {
                text = format!(
                    "{}{}",
                    self.pending_raw.remove(&item_id).unwrap_or_default(),
                    text
                );
                if text.trim().is_empty() {
                    self.pending_raw.insert(item_id, text);
                    return Vec::new();
                }
                self.pending_summary.remove(&item_id);
                opening.push(reasoning_summary_part_added_event(&item_id, &output_index));
            }
            let entry = self.texts.entry(item_id.clone()).or_default();
            entry.push_str(&text);
            let mut events = opening;
            events.push(reasoning_summary_text_event(
                &item_id,
                &output_index,
                "delta",
                &text,
            ));
            return events;
        }

        if kind.starts_with("response.reasoning_summary_") {
            if !self.allowed {
                return Vec::new();
            }
            let Some(item_id) = item_id else {
                return vec![chunk];
            };
            if self.native.contains(&item_id) {
                return vec![chunk];
            }
            if self.texts.contains_key(&item_id) {
                return Vec::new();
            }
            let text = if kind.ends_with(".delta") {
                chunk.get("delta").and_then(Value::as_str)
            } else if kind.contains("_part.") {
                chunk
                    .get("part")
                    .and_then(|part| part.get("text"))
                    .and_then(Value::as_str)
            } else {
                chunk.get("text").and_then(Value::as_str)
            };
            if text.is_some_and(|text| !text.trim().is_empty()) {
                self.native.insert(item_id.clone());
                self.pending_raw.remove(&item_id);
                let mut events = self.pending_summary.remove(&item_id).unwrap_or_default();
                events.push(chunk);
                return events;
            }
            self.pending_summary.entry(item_id).or_default().push(chunk);
            return Vec::new();
        }

        if kind == "response.output_item.added" || kind == "response.output_item.done" {
            let is_reasoning = chunk
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("reasoning");
            if is_reasoning {
                if kind == "response.output_item.added" {
                    let missing = chunk
                        .get("item")
                        .and_then(|item| item.get("summary"))
                        .is_none_or(Value::is_null);
                    if missing {
                        chunk["item"]["summary"] = Value::Array(Vec::new());
                    }
                } else if self.allowed {
                    let item_id = chunk
                        .get("item")
                        .and_then(|item| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    self.pending_summary.remove(&item_id);
                    self.pending_raw.remove(&item_id);
                    if let Some(item) = chunk.get_mut("item") {
                        self.finish_item(item);
                    }
                    let mut events = self.close(&item_id, &output_index);
                    events.push(chunk);
                    return events;
                }
            }
            return vec![chunk];
        }

        if (kind == "response.completed" || kind == "response.incomplete") && self.allowed {
            if let Some(output) = chunk
                .get_mut("response")
                .and_then(|response| response.get_mut("output"))
                .and_then(Value::as_array_mut)
            {
                for item in output.iter_mut() {
                    self.finish_item(item);
                }
            }
        }
        vec![chunk]
    }
}

pub(super) struct ResponsesDelivery {
    app: Option<crate::Shared>,
    route_id: String,
    compact: bool,
    upstream_wire: crate::wire::Wire,
    wrapper: WrapperState,
    raw_tool_calls: RawToolCallTextFilter,
    empty: EmptyMessageStream,
    transcript: Option<TranscriptStream>,
    fragments: Option<Rejoiner>,
    phase: Option<ActivityPhaseStream>,
    workspace_handoff: Option<WorkspaceHandoff>,
    codex: bool,
    required_call_choice: Option<String>,
    trailing_progress: usize,
    progress_loop_checkpoint: bool,
    model: String,
    lifecycle_choices: HashSet<String>,
    tool_search_recovery: bool,
    lifecycle_gate_pending: bool,
    lifecycle_candidate: bool,
    lifecycle_message_ids: HashSet<String>,
    lifecycle_buffered: Vec<Value>,
    handoff_trailing: usize,
    handoff_goal_context: bool,
    trace_context: Value,
    input_token_floor: Option<u64>,
    input_token_upper_bound: Option<u64>,
    output_budget: Option<u64>,
    bridged: bool,
    tools: super::generation_restore::StreamRestorer,
    web_search_request: Option<std::sync::Arc<Value>>,
    image_generation: Option<image_generation::StreamState>,
    image_input_references: HashSet<String>,
    web_search_adapter: ProviderHiddenWebSearchStreamAdapter,
    reasoning_summary: ReasoningSummaryDelivery,
    terminal: CompletionState,
}

impl ResponsesDelivery {
    pub(super) fn new(codex: bool, codex_desktop: bool) -> Self {
        Self {
            app: None,
            route_id: String::new(),
            compact: false,
            upstream_wire: crate::wire::Wire::Responses,
            wrapper: WrapperState::default(),
            raw_tool_calls: RawToolCallTextFilter::new(),
            empty: EmptyMessageStream::new(),
            transcript: None,
            fragments: None,
            phase: (codex && codex_desktop).then(ActivityPhaseStream::new),
            workspace_handoff: None,
            codex,
            required_call_choice: None,
            trailing_progress: 0,
            progress_loop_checkpoint: false,
            model: String::new(),
            lifecycle_choices: HashSet::new(),
            tool_search_recovery: false,
            lifecycle_gate_pending: false,
            lifecycle_candidate: false,
            lifecycle_message_ids: HashSet::new(),
            lifecycle_buffered: Vec::new(),
            handoff_trailing: 0,
            handoff_goal_context: false,
            trace_context: Value::Null,
            input_token_floor: None,
            input_token_upper_bound: None,
            output_budget: None,
            bridged: false,
            tools: super::generation_restore::StreamRestorer::default(),
            web_search_request: None,
            image_generation: None,
            image_input_references: HashSet::new(),
            web_search_adapter: ProviderHiddenWebSearchStreamAdapter::new(&Value::Null),
            reasoning_summary: ReasoningSummaryDelivery::new(false),
            terminal: CompletionState::default(),
        }
    }

    pub(super) fn required_call(
        mut self,
        choice: Option<String>,
        trailing_progress: usize,
        model: &str,
    ) -> Self {
        self.required_call_choice = choice;
        self.trailing_progress = trailing_progress;
        self.model = model.to_owned();
        self.terminal = CompletionState::new(model);
        self
    }

    pub(super) fn app(mut self, app: crate::Shared) -> Self {
        self.app = Some(app);
        self
    }

    pub(super) fn route_id(mut self, route_id: &str) -> Self {
        self.route_id = route_id.to_owned();
        self
    }

    pub(super) fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    pub(super) fn upstream_wire(mut self, wire: crate::wire::Wire) -> Self {
        self.upstream_wire = wire;
        self
    }

    /// A route that spent an item budget on a response whose progress was
    /// already visible is charged with the route's own one-shot item-cap
    /// strike.  The original records it from the exception before the failed
    /// terminal is handed back; there is no HTTP failure for the outer
    /// gateway to see after this point.
    fn record_item_cap_failure(&self, reason: &str) {
        let Some(app) = self.app.as_ref() else { return };
        if self.route_id.is_empty() {
            return;
        }
        let config = app.config.read().unwrap();
        let Some(route) = config.routes.iter().find(|route| route.id == self.route_id) else {
            return;
        };
        let group_deployments = config.group_deployment_count(&route.name);
        let text = format!("responses stream incomplete: {reason}");
        let mut exception =
            super::trace_details::exception(route, self.upstream_wire, 0, text.as_bytes());
        if let Some(object) = exception.as_object_mut() {
            object.insert("class".into(), "RuntimeError".into());
            object.insert("status_code".into(), Value::Null);
            object.insert("reason".into(), "upstream-incomplete-terminal".into());
            object.insert("recovery_policy".into(), "recovery_cooldown".into());
        }
        let null = Value::Null;
        let body = self.web_search_request.as_deref().unwrap_or(&null);
        let _ = super::recovery::record(
            &app.settings,
            route,
            super::recovery::Failure::ItemCap,
            self.compact,
            group_deployments,
            Some(&super::recovery::CooldownTrace {
                activity: &app.activity,
                body,
                exception: Some(exception),
            }),
        );
    }

    pub(super) fn lifecycle_recovery(mut self, choices: HashSet<String>) -> Self {
        self.lifecycle_gate_pending = !choices.is_empty();
        self.lifecycle_choices = choices;
        self
    }

    pub(super) fn tool_search_recovery(mut self, allowed: bool) -> Self {
        self.tool_search_recovery =
            allowed && self.required_call_choice.as_deref() == Some("required");
        self.lifecycle_gate_pending |= self.tool_search_recovery;
        self
    }

    pub(super) fn progress_loop_checkpoint(mut self, checkpoint: bool) -> Self {
        self.progress_loop_checkpoint = checkpoint;
        self
    }

    pub(super) fn workspace_handoff(mut self, continued: Option<bool>) -> Self {
        self.workspace_handoff = continued.map(WorkspaceHandoff::new);
        self
    }

    pub(super) fn handoff_summary(mut self, trailing: usize, goal_context: bool) -> Self {
        self.handoff_trailing = trailing;
        self.handoff_goal_context = goal_context;
        self
    }

    pub(super) fn responses_fragments(mut self, enabled: bool, join_messages: bool) -> Self {
        self.fragments = enabled.then(|| Rejoiner::new(join_messages));
        self
    }

    pub(super) fn trace_context(mut self, context: Value) -> Self {
        self.trace_context = context;
        self
    }

    pub(super) fn input_token_floor(mut self, floor: Option<u64>) -> Self {
        self.input_token_floor = floor;
        self
    }

    pub(super) fn input_token_upper_bound(mut self, bound: Option<u64>) -> Self {
        self.input_token_upper_bound = bound;
        self
    }

    pub(super) fn output_budget(mut self, budget: Option<u64>) -> Self {
        self.output_budget = budget;
        self
    }

    pub(super) fn bridged(mut self, bridged: bool) -> Self {
        self.bridged = bridged;
        self
    }

    pub(super) fn restore_tools(mut self, request: &Value) -> Self {
        self.tools = super::generation_restore::StreamRestorer::new(request);
        self
    }

    pub(super) fn web_search_request(mut self, request: impl Into<std::sync::Arc<Value>>) -> Self {
        let request = request.into();
        self.web_search_adapter = ProviderHiddenWebSearchStreamAdapter::new(request.as_ref());
        self.reasoning_summary = ReasoningSummaryDelivery::new(
            web_search_native::public_reasoning_is_allowed(Some(request.as_ref())),
        );
        self.web_search_request = Some(request);
        self
    }

    pub(super) fn image_input_references(mut self, request: &Value) -> Self {
        self.image_input_references = image_inputs::request_image_references(request);
        self
    }

    pub(super) fn image_generation_request(mut self, request: &Value) -> Self {
        if super::capability_state::request_has_image_generation_tool(request) {
            self.image_generation = Some(image_generation::StreamState::new(request));
        }
        self
    }

    fn normalize_usage(&self, value: &mut Value) -> bool {
        if !responses_terminal::is_completed_event(value) || !value["response"].is_object() {
            return false;
        }
        crate::wire_response::apply_codex_usage(
            &mut value["response"],
            self.input_token_floor,
            self.input_token_upper_bound,
        )
    }

    fn encode(value: &Value) -> Vec<u8> {
        let kind = value["type"].as_str().unwrap_or_default();
        format!("event: {kind}\ndata: {value}\n\n").into_bytes()
    }

    fn lifecycle_message_fragment(&mut self, value: &Value) -> (bool, Option<String>) {
        let kind = value["type"].as_str().unwrap_or_default();
        if matches!(
            kind,
            "response.output_item.added" | "response.output_item.done"
        ) {
            let item = &value["item"];
            if item["type"] != "message"
                || !item["role"]
                    .as_str()
                    .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
            {
                return (false, None);
            }
            if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) {
                self.lifecycle_message_ids.insert(id.to_owned());
            }
            let text = item["content"]
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect::<String>()
                })
                .or_else(|| item["content"].as_str().map(str::to_owned))
                .unwrap_or_default();
            return (true, (!text.trim().is_empty()).then_some(text));
        }
        if matches!(
            kind,
            "response.output_text.delta" | "response.output_text.done"
        ) {
            let text = if kind == "response.output_text.delta" {
                value["delta"].as_str()
            } else {
                value["text"].as_str()
            };
            return (
                true,
                text.filter(|text| !text.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        let item_id = value["item_id"].as_str();
        if !item_id.is_some_and(|id| self.lifecycle_message_ids.contains(id)) {
            return (false, None);
        }
        if matches!(
            kind,
            "response.content_part.added" | "response.content_part.done"
        ) {
            return (
                true,
                value["part"]["text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        if kind == "response.output_text.annotation.added" {
            return (true, None);
        }
        (false, None)
    }

    fn buffer_lifecycle(&mut self, value: Value) -> LifecycleBuffer {
        if !(self.lifecycle_candidate || self.lifecycle_gate_pending) {
            return LifecycleBuffer::Pass(value);
        }
        let (relevant, fragment) = self.lifecycle_message_fragment(&value);
        if !relevant {
            return LifecycleBuffer::Pass(value);
        }
        if self.lifecycle_gate_pending {
            if let Some(fragment) = fragment.as_deref() {
                self.lifecycle_gate_pending = false;
                self.lifecycle_candidate = fragment
                    .trim_start()
                    .chars()
                    .next()
                    .is_some_and(|first| matches!(first, '[' | '{' | '`'));
            }
            if self.lifecycle_gate_pending {
                self.lifecycle_buffered.push(value);
                return LifecycleBuffer::Hold;
            }
            if !self.lifecycle_candidate {
                self.lifecycle_buffered.push(value);
                return LifecycleBuffer::Release(std::mem::take(&mut self.lifecycle_buffered));
            }
        }
        self.lifecycle_buffered.push(value);
        LifecycleBuffer::Hold
    }

    fn recovered_lifecycle_terminal(&self, value: &Value) -> Option<(Value, Value, Value)> {
        if !self.lifecycle_candidate || value["type"] != "response.completed" {
            return None;
        }
        let response = value.get("response")?;
        let output = response["output"].as_array()?;
        let assistants: Vec<(usize, &Value)> = output
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item["type"] == "message"
                    && item["role"]
                        .as_str()
                        .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
            })
            .collect();
        if assistants.len() != 1
            || output
                .iter()
                .any(|item| !matches!(item["type"].as_str(), Some("message" | "reasoning")))
        {
            return None;
        }
        let (call_index, message) = assistants[0];
        let mut text = if let Some(text) = message["content"].as_str() {
            text.trim().to_owned()
        } else {
            let content = message["content"].as_array()?;
            if content.len() != 1
                || content[0]["type"] != "output_text"
                || !content[0]["text"].is_string()
            {
                return None;
            }
            content[0]["text"].as_str()?.trim().to_owned()
        };
        if text.starts_with("```") && text.ends_with("```") {
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() < 3 {
                return None;
            }
            text = lines[1..lines.len() - 1].join("\n").trim().to_owned();
        }
        let parsed = super::codex_contract::strict_json(&text)?;
        let entries = parsed.as_array()?;
        if entries.len() != 1 {
            return None;
        }
        let entry = entries[0].as_object()?;
        if entry.len() != 2 || !entry.contains_key("name") || !entry.contains_key("parameters") {
            return None;
        }
        let name = entry["name"].as_str()?;
        let recovered_tool_search = name == "tool_search" && self.tool_search_recovery;
        if !self.lifecycle_choices.contains(name) && !recovered_tool_search {
            return None;
        }
        let parameters = entry["parameters"].as_object()?;
        if recovered_tool_search {
            if parameters
                .keys()
                .any(|key| !matches!(key.as_str(), "query" | "limit"))
                || !parameters
                    .get("query")
                    .and_then(Value::as_str)
                    .is_some_and(|query| !query.trim().is_empty())
            {
                return None;
            }
            if parameters
                .get("limit")
                .is_some_and(|limit| limit.as_u64().is_none_or(|value| value == 0))
            {
                return None;
            }
        } else if name == "list_agents" && !parameters.is_empty() {
            return None;
        }
        if !recovered_tool_search && name == "followup_task" {
            if parameters.len() != 2
                || !["message", "target"].iter().all(|key| {
                    parameters
                        .get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty())
                })
            {
                return None;
            }
        } else if !recovered_tool_search && !matches!(name, "list_agents" | "wait_agent") {
            return None;
        }
        let identifier = uuid::Uuid::new_v4().simple().to_string();
        let call = if recovered_tool_search {
            serde_json::json!({
                "id":format!("tsc_recovered_{identifier}"),
                "type":"tool_search_call",
                "status":"completed",
                "call_id":format!("call_recovered_{identifier}"),
                "execution":"client",
                "arguments":Value::Object(parameters.clone())
            })
        } else {
            let arguments = if name == "list_agents" {
                "{}".to_owned()
            } else {
                serde_json::to_string(&Value::Object(parameters.clone())).ok()?
            };
            serde_json::json!({
                "id":format!("fc_recovered_{identifier}"),
                "type":"function_call",
                "status":"completed",
                "call_id":format!("call_recovered_{identifier}"),
                "name":name,
                "namespace":"collaboration",
                "arguments":arguments
            })
        };
        let mut modified = value.clone();
        let response = modified["response"].as_object_mut()?;
        let output = response.get_mut("output")?.as_array_mut()?;
        output[call_index] = call.clone();
        response.insert("status".into(), "completed".into());
        response.insert("end_turn".into(), false.into());
        response.remove("output_text");
        response.remove("incomplete_details");
        let model = value.get("model").cloned();
        let mut added_item = call.clone();
        added_item["status"] = "in_progress".into();
        let mut added = serde_json::json!({
            "type":"response.output_item.added",
            "output_index":call_index,
            "item":added_item
        });
        let mut done = serde_json::json!({
            "type":"response.output_item.done",
            "output_index":call_index,
            "item":call
        });
        if let Some(model) = model {
            if let Some(added) = added.as_object_mut() {
                added.insert("model".into(), model.clone());
            }
            if let Some(done) = done.as_object_mut() {
                done.insert("model".into(), model);
            }
        }
        if let Some(app) = &self.app {
            app.activity.record(
                "route-trace",
                serde_json::json!({
                    "event":"codex_textual_lifecycle_call_recovered",
                    "model":self.model,
                    "choice":name,
                    "recovery":if recovered_tool_search {
                        "exact_declared_tool_search_transcript"
                    } else {
                        "exact_repeated_declared_lifecycle_transcript"
                    }
                }),
            );
        }
        Some((added, done, modified))
    }

    fn record_workspace_handoff_trace(&self, continued: bool) {
        if let Some(app) = &self.app {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace_from_context(
                    &self.trace_context,
                    "codex_workspace_handoff",
                    serde_json::json!({"continued": !continued}),
                ),
            );
        }
    }

    fn emit_phase_values(&mut self, values: Vec<Value>) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for value in values {
            if let Some(phase) = &mut self.phase {
                for value in phase.feed(value) {
                    out.push(Self::encode(&value));
                }
            } else {
                out.push(Self::encode(&value));
            }
        }
        out
    }

    fn emit_values(&mut self, values: Vec<Value>) -> Vec<Vec<u8>> {
        let mut after_workspace = Vec::new();
        for value in values {
            let (values, repaired) = if let Some(workspace) = self.workspace_handoff.as_mut() {
                let was_repaired = workspace.repaired();
                let values = workspace.feed(value);
                let repaired =
                    (!was_repaired && workspace.repaired()).then_some(workspace.continued());
                (values, repaired)
            } else {
                (vec![value], None)
            };
            after_workspace.extend(values);
            if let Some(continued) = repaired {
                self.record_workspace_handoff_trace(continued);
            }
        }
        self.emit_phase_values(after_workspace)
    }

    fn shape_item_frame(&self, value: &mut Value) {
        if self.required_call_choice.is_none()
            || !matches!(
                value["type"].as_str(),
                Some("response.output_item.added" | "response.output_item.done")
            )
        {
            return;
        }
        let item = &mut value["item"];
        if item["type"] == "message"
            && item["role"]
                .as_str()
                .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
            && !item["phase"]
                .as_str()
                .is_some_and(|phase| phase.eq_ignore_ascii_case("commentary"))
        {
            item["phase"] = "commentary".into();
        }
    }

    fn shape_completed_frame(&self, mut value: Value) -> Value {
        if value["type"] != "response.completed" || !value["response"].is_object() {
            return value;
        }
        let has_tool_call = value["response"]["output"]
            .as_array()
            .is_some_and(|output| output.iter().any(is_tool_call));
        if has_tool_call {
            return value;
        }
        let assistant_items: Vec<&Value> = value["response"]["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                item["type"] == "message"
                    && item["role"]
                        .as_str()
                        .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
                    // Chat may emit an empty refusal alongside the only visible message.
                    && !empty_assistant_message(item)
            })
            .collect();
        let Some(choice) = self.required_call_choice.as_deref() else {
            let progress_only = !assistant_items.is_empty()
                && assistant_items.iter().all(|item| {
                    item["phase"] == "commentary"
                        || (item["phase"].is_null()
                            && super::codex_commentary::is_browser_completion_directive(
                                &response_assistant_text(item),
                            ))
                });
            if self.codex
                && value["response"]["status"] == "completed"
                && value["response"]["end_turn"].is_null()
                && value["response"]["error"].is_null()
                && value["error"].is_null()
                && progress_only
            {
                // The browser marker closes the browser activity. It is not
                // the user's answer and must leave the model one more turn to
                // provide the completion message. Preserve the marker so the
                // browser host can observe the close event.
                for item in value["response"]["output"].as_array_mut().unwrap() {
                    if item["type"] == "message" && item["role"] == "assistant" {
                        item["phase"] = "commentary".into();
                    }
                }
                value["response"]["end_turn"] = false.into();
                return value;
            }
            return value;
        };
        if value["response"]["end_turn"] == false
            && !assistant_items.is_empty()
            && assistant_items
                .iter()
                .all(|item| item["phase"] == "commentary")
        {
            return value;
        }
        if self.trailing_progress >= 2 {
            let label = if self.model.trim().is_empty() {
                "the requested model"
            } else {
                self.model.trim()
            };
            return responses_terminal::failed_event(
                if label == "the requested model" {
                    ""
                } else {
                    label
                },
                "invalid_request_error",
                "invalid_prompt",
                super::codex_contract::required_call_unanswered_message(label, choice),
            );
        }
        let response = value["response"]
            .as_object_mut()
            .expect("response object checked above");
        if !response.get("output").is_some_and(Value::is_array) {
            response.insert("output".into(), serde_json::json!([]));
        }
        let output = response["output"]
            .as_array_mut()
            .expect("output array installed above");
        for item in output.iter_mut() {
            if item["type"] == "message"
                && item["role"]
                    .as_str()
                    .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
            {
                item["phase"] = "commentary".into();
                item["status"] = "completed".into();
            }
        }
        let continuation = if choice == "wait_agent" {
            super::codex_contract::WAIT_AGENT_CONTINUATION_MESSAGE
        } else {
            super::codex_contract::REQUIRED_CALL_CONTINUATION_MESSAGE
        };
        output.push(serde_json::json!({
            "id":format!("msg_required_call_{}",uuid::Uuid::new_v4().simple()),
            "type":"message",
            "status":"completed",
            "role":"assistant",
            "phase":"commentary",
            "content":[{
                "type":"output_text",
                "text":continuation,
                "annotations":[]
            }]
        }));
        response.insert("status".into(), "completed".into());
        response.remove("incomplete_details");
        response.insert("end_turn".into(), false.into());
        value
    }

    /// The original `progress_loop_terminal`: once a replay carries repeated
    /// tool-free progress messages or the recovery checkpoint, a completed
    /// commentary-only response stops the turn instead of replaying it again.
    /// It runs before required-call recovery and applies to every Responses
    /// stream, including clients that carry no Codex metadata.
    fn progress_loop_failure(&self, value: &Value) -> Option<Value> {
        if value["type"] != "response.completed"
            || (self.trailing_progress < 2 && !self.progress_loop_checkpoint)
        {
            return None;
        }
        let response = value.get("response")?.as_object()?;
        let output = response.get("output")?.as_array()?;
        if !responses_terminal::commentary_only(output) {
            return None;
        }
        let label = if self.model.trim().is_empty() {
            "the requested model"
        } else {
            self.model.trim()
        };
        Some(responses_terminal::failed_event(
            if label == "the requested model" {
                ""
            } else {
                label
            },
            "invalid_request_error",
            "invalid_prompt",
            format!(
                "{} continued returning progress-only commentary after the router's recovery checkpoint. The router stopped this turn to prevent an infinite replay; review the current work and start a new turn.",
                label
            ),
        ))
    }

    fn handoff_summary_terminal(&self, value: &Value) -> Option<Value> {
        if !self.codex || self.handoff_goal_context || value["type"] != "response.completed" {
            return None;
        }
        let response = value.get("response")?.as_object()?;
        let output = response.get("output")?.as_array()?;
        if output.is_empty() || output.iter().any(is_tool_call) {
            return None;
        }
        let assistant_messages: Vec<&Value> = output
            .iter()
            .filter(|item| {
                item["type"] == "message"
                    && item["role"]
                        .as_str()
                        .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
            })
            .collect();
        if !assistant_messages
            .iter()
            .any(|item| codex_handoff::is_context_handoff_summary(&response_assistant_text(item)))
        {
            return None;
        }
        if response.get("end_turn") == Some(&Value::Bool(false))
            && !assistant_messages.is_empty()
            && assistant_messages
                .iter()
                .all(|item| item["phase"] == "commentary")
        {
            return None;
        }
        let trailing = self.handoff_trailing;
        if trailing >= 1 {
            let label = if self.model.trim().is_empty() {
                "the requested model"
            } else {
                self.model.trim()
            };
            if let Some(app) = &self.app {
                app.activity.record(
                    "route-trace",
                    super::codex_contract::route_trace_from_context(
                        &self.trace_context,
                        "codex_handoff_summary_terminal",
                        serde_json::json!({
                            "trailing_handoff_summaries": trailing,
                            "assistant_messages": assistant_messages.len(),
                            "reason": "handoff_summary_unanswered"
                        }),
                    ),
                );
            }
            return Some(responses_terminal::failed_event(
                if label == "the requested model" {
                    ""
                } else {
                    label
                },
                "invalid_request_error",
                "invalid_prompt",
                format!(
                    "{label} kept returning a context handoff summary instead of the user's result after the router continued the turn. The router stopped this turn to prevent an endless replay; review the current work and start a new turn."
                ),
            ));
        }
        let mut modified = value.clone();
        {
            let response = modified["response"].as_object_mut()?;
            let output = response.get_mut("output")?.as_array_mut()?;
            for item in output.iter_mut() {
                if item["type"] == "message"
                    && item["role"]
                        .as_str()
                        .is_some_and(|role| role.eq_ignore_ascii_case("assistant"))
                {
                    item["phase"] = "commentary".into();
                    item["status"] = "completed".into();
                }
            }
            output.push(serde_json::json!({
                "id":format!("msg_handoff_continue_{}",uuid::Uuid::new_v4().simple()),
                "type":"message",
                "status":"completed",
                "role":"assistant",
                "phase":"commentary",
                "content":[{
                    "type":"output_text",
                    "text":codex_handoff::HANDOFF_CONTINUATION_MESSAGE,
                    "annotations":[]
                }]
            }));
            response.insert("status".into(), "completed".into());
            response.remove("incomplete_details");
            response.insert("end_turn".into(), false.into());
        }
        if let Some(app) = &self.app {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace_from_context(
                    &self.trace_context,
                    "codex_handoff_summary_continuation",
                    serde_json::json!({
                        "trailing_handoff_summaries": trailing,
                        "assistant_messages": assistant_messages.len()
                    }),
                ),
            );
        }
        Some(modified)
    }

    fn shape_frame(&self, mut value: Value) -> Value {
        self.shape_item_frame(&mut value);
        self.shape_completed_frame(value)
    }

    fn deliver_frame(&mut self, value: Value) -> Vec<Vec<u8>> {
        let values = match self.transcript.as_mut() {
            Some(transcript) => transcript.feed(value),
            None => vec![value],
        };
        let mut output = Vec::new();
        for value in values {
            let value = self.shape_frame(value);
            let emitted = self.empty.feed(value);
            output.extend(self.emit_values(emitted));
        }
        output
    }

    fn deliver_generated(&mut self, mut values: Vec<Value>) -> Vec<Vec<u8>> {
        for value in &mut values {
            if responses_terminal::is_completed_event(value) && value["response"].is_object() {
                web_search_native::sanitize_response_web_search_call_items(
                    &mut value["response"],
                    None,
                );
                crate::wire_response::apply_codex_usage(
                    &mut value["response"],
                    self.input_token_floor,
                    None,
                );
            }
        }
        if !self.codex {
            return values.iter().map(Self::encode).collect();
        }
        let mut output = Vec::new();
        for value in values {
            let emitted = self.empty.feed(value);
            output.extend(self.emit_values(emitted));
        }
        output
    }

    fn deliver_completed_events(&mut self, events: Vec<Value>, reason: &str) -> Vec<Vec<u8>> {
        if let Some(app) = &self.app {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace_from_context(
                    &self.trace_context,
                    "responses_active_stream_synthesized_completed_event",
                    serde_json::json!({
                        "reason": reason,
                        "already_yielded_visible_output": true
                    }),
                ),
            );
        }
        self.deliver_generated(events)
    }

    /// Synthesize the original terminal after image-generation output when the
    /// upstream stream ended without a completed response.
    pub(super) fn image_generation_completion_event(&self, reason: &str) -> Option<Value> {
        let completed = self.terminal.image_generation_completion_event()?;
        if let Some(app) = &self.app {
            app.activity.record(
                "route-trace",
                super::codex_contract::route_trace_from_context(
                    &self.trace_context,
                    "responses_active_stream_synthesized_completed_event",
                    serde_json::json!({
                        "reason": reason,
                        "already_yielded_visible_output": true
                    }),
                ),
            );
        }
        Some(completed)
    }

    pub(super) fn finish_image_generation_completion(&mut self, reason: &str) -> Vec<Vec<u8>> {
        let Some(completed) = self.image_generation_completion_event(reason) else {
            return Vec::new();
        };
        self.terminal.remember(&completed);
        self.deliver_generated(vec![completed])
    }

    fn release_lifecycle(&mut self) -> Vec<Vec<u8>> {
        self.lifecycle_gate_pending = false;
        self.lifecycle_candidate = false;
        let released = std::mem::take(&mut self.lifecycle_buffered);
        let mut output = Vec::new();
        for held in released {
            output.extend(self.deliver_frame(held));
        }
        output
    }

    fn has_named_error(value: &Value) -> bool {
        [&value["response"]["error"], &value["error"]]
            .into_iter()
            .any(|error| {
                error.as_object().is_some_and(|error| {
                    ["code", "type", "message", "detail"].iter().any(|key| {
                        error
                            .get(*key)
                            .and_then(Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                })
            })
    }

    fn is_unresolved_incomplete(value: &Value) -> bool {
        matches!(
            value["type"].as_str(),
            Some("response.incomplete" | "response.cancelled")
        ) || matches!(
            value["response"]["status"]
                .as_str()
                .or_else(|| value["status"].as_str()),
            Some("incomplete" | "cancelled")
        )
    }

    /// Consume one final response frame exactly once.
    ///
    /// The wrapper filter keeps per-item state, so every caller must pass a
    /// physical frame here once rather than reprocessing an already delivered
    /// frame. The delivery stream below has one such boundary.
    pub(super) fn push(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let Ok(text) = std::str::from_utf8(frame) else {
            return vec![frame.to_vec()];
        };
        let sanitized = reasoning_wrapper::sanitize_frame(text, &mut self.wrapper);
        let Some(mut original) = replay::frame_json(sanitized.as_bytes()) else {
            return vec![sanitized.into_bytes()];
        };
        let before = original.clone();
        if !self.tools.normalize_event(&mut original) {
            return Vec::new();
        }
        let consumed = self.web_search_adapter.consume(original);
        if consumed.is_empty() {
            return Vec::new();
        }
        let single_original = consumed.len() == 1 && consumed[0] == before;
        let mut output = Vec::new();
        for value in consumed {
            output.extend(self.push_decoded_value(
                value,
                single_original.then(|| sanitized.clone()),
                self.web_search_request.is_some(),
            ));
        }
        output
    }

    pub(super) fn remember_created_response(&mut self, value: &Value) {
        self.terminal.remember(value);
    }

    fn push_decoded_value(
        &mut self,
        mut value: Value,
        mut original_text: Option<String>,
        apply_web_search_sanitizer: bool,
    ) -> Vec<Vec<u8>> {
        let mut rewritten = false;
        if apply_web_search_sanitizer {
            match web_search_native::sanitize_web_search_stream_chunk(
                &mut value,
                self.web_search_request.as_deref(),
            ) {
                ChunkOutcome::Drop => return Vec::new(),
                ChunkOutcome::Changed => {
                    rewritten = true;
                    original_text = None;
                }
                ChunkOutcome::Unchanged => {}
            }
        }
        if image_inputs::sanitize_with_image_references(&mut value, &self.image_input_references) {
            rewritten = true;
            original_text = None;
        }
        if image_generation::normalize_image_generation_result_status(&mut value) {
            rewritten = true;
            original_text = None;
        }
        let before_feed = value.clone();
        let fed = if apply_web_search_sanitizer {
            self.reasoning_summary.feed(value)
        } else {
            vec![value]
        };
        if fed.is_empty() {
            return Vec::new();
        }
        let fed_unchanged = fed.len() == 1 && fed[0] == before_feed;
        if !fed_unchanged {
            original_text = None;
            rewritten = true;
        }
        let mut outputs = Vec::new();
        let mut values = if let Some(rejoin) = self.fragments.as_mut() {
            let before = fed.clone();
            let values = fed
                .into_iter()
                .flat_map(|value| rejoin.feed(value))
                .collect::<Vec<_>>();
            if values != before {
                rewritten = true;
                original_text = None;
            }
            values
        } else {
            fed
        };
        if let Some(state) = self.image_generation.as_mut() {
            let before = values.clone();
            let mut delivered = Vec::new();
            for value in values {
                delivered.extend(state.deliver(value));
            }
            if delivered != before {
                rewritten = true;
                original_text = None;
            }
            values = delivered;
        }
        for value in values {
            outputs.extend(self.push_fed_value(value, original_text.clone(), rewritten));
        }
        outputs
    }

    fn push_fed_value(
        &mut self,
        mut value: Value,
        original_text: Option<String>,
        mut rewritten: bool,
    ) -> Vec<Vec<u8>> {
        let outcome =
            web_search_native::sanitize_stream_chunk(&mut value, &mut self.raw_tool_calls);
        if outcome == ChunkOutcome::Drop {
            return Vec::new();
        }
        if self.codex
            && value["type"] == "response.output_item.done"
            && responses_terminal::is_unfinished_client_call(&value["item"])
        {
            self.terminal
                .suppress_unfinished_client_call(&value["item"]);
            return Vec::new();
        }
        self.terminal.remember(&value);
        rewritten |= outcome == ChunkOutcome::Changed;

        if !self.bridged
            && let Some(ItemCapOutcome::Completed(events)) = self.terminal.interrupted_tool_step(
                &value,
                self.codex,
                self.output_budget,
                self.trailing_progress,
            )
        {
            let completed_echo = events
                .last()
                .is_some_and(CompletionState::has_completed_call_in_terminal);
            let reason = if completed_echo {
                "output limit after completed client tool call"
            } else {
                "output limit during client tool call"
            };
            return self.deliver_completed_events(events, reason);
        }
        if !self.bridged && responses_terminal::is_incomplete_terminal(&value) {
            let reason = responses_terminal::incomplete_terminal_reason(&value);
            let output_limit = responses_terminal::is_output_limit_reason(&reason);
            let mut completed_compat = self
                .terminal
                .output_limit_direct_completed(&value, self.output_budget)
                .map(|event| {
                    (
                        event,
                        "responses_stream_output_limit_incomplete_completed_compat",
                    )
                });
            if completed_compat.is_none() {
                let custom_events = self.terminal.custom_tool_completion_events();
                if !custom_events.is_empty() {
                    return self.deliver_generated(custom_events);
                }
                if output_limit {
                    let Some(completed) = self
                        .terminal
                        .output_limit_state_completed(&value, self.output_budget)
                    else {
                        return self
                            .deliver_generated(vec![self.terminal.upstream_incomplete_failure()]);
                    };
                    completed_compat = Some((
                        completed,
                        "responses_stream_output_limit_state_completed_compat",
                    ));
                }
            }
            if let Some((mut completed, trace_event)) = completed_compat {
                // A completed stream closes the Codex turn by default, even if
                // the only message before the output limit was progress.
                if self.codex
                    && !self.compact
                    && value["type"] == "response.incomplete"
                    && !Self::has_named_error(&value)
                    && completed["response"]["end_turn"].is_null()
                    && completed["response"]["output"]
                        .as_array()
                        .is_some_and(|items| responses_terminal::commentary_only(items))
                {
                    completed["response"]["end_turn"] = false.into();
                }
                self.normalize_usage(&mut completed);
                if let Some(app) = &self.app {
                    app.activity.record(
                        "route-trace",
                        super::codex_contract::route_trace_from_context(
                            &self.trace_context,
                            trace_event,
                            serde_json::json!({
                                "reason": reason,
                                "end_turn": completed["response"]["end_turn"],
                                "response": super::trace_details::trace_response_summary(
                                    &completed["response"]
                                ),
                            }),
                        ),
                    );
                }
                self.terminal.remember(&completed);
                value = completed;
                rewritten = true;
            } else if responses_terminal::is_item_cap_reason(&reason) {
                return match self
                    .terminal
                    .item_cap_outcome(&value, self.trailing_progress)
                {
                    ItemCapOutcome::Completed(events) => {
                        let completed_tool = events
                            .last()
                            .is_some_and(CompletionState::has_completed_call_in_terminal);
                        let reason = if completed_tool {
                            "route item cap after completed client tool call"
                        } else {
                            "route item cap; continuing unfinished agent turn"
                        };
                        self.deliver_completed_events(events, reason)
                    }
                    ItemCapOutcome::Failed(failed) => {
                        self.record_item_cap_failure(&reason);
                        self.deliver_generated(vec![failed])
                    }
                };
            } else {
                if let Some(completed) = self.terminal.tool_call_only_completed() {
                    return self.deliver_generated(vec![completed]);
                }
                if !Self::has_named_error(&value) && Self::is_unresolved_incomplete(&value) {
                    return self
                        .deliver_generated(vec![self.terminal.upstream_incomplete_failure()]);
                }
            }
        }

        rewritten |= self.normalize_usage(&mut value);
        if let Some(terminal) = self.handoff_summary_terminal(&value) {
            let mut output = self.release_lifecycle();
            output.extend(self.deliver_frame(terminal));
            return output;
        }
        if let Some(failed) = self.progress_loop_failure(&value) {
            if self.codex {
                let mut output = self.release_lifecycle();
                output.extend(self.deliver_frame(failed));
                return output;
            }
            return vec![Self::encode(&failed)];
        }

        let completed = responses_terminal::is_completed_event(&value);
        let recovered = (completed && self.codex && self.lifecycle_candidate)
            .then(|| self.recovered_lifecycle_terminal(&value))
            .flatten();
        let missing_tool_events = if completed && recovered.is_none() {
            self.terminal.missing_completed_tool_events(&value)
        } else {
            Vec::new()
        };

        if completed
            && (self.lifecycle_candidate
                || self.lifecycle_gate_pending
                || !self.lifecycle_buffered.is_empty())
        {
            if let Some((added, done, terminal)) = recovered {
                self.lifecycle_gate_pending = false;
                self.lifecycle_candidate = false;
                self.lifecycle_buffered.clear();
                let mut output = self.deliver_frame(added);
                output.extend(self.deliver_frame(done));
                output.extend(self.deliver_frame(terminal));
                return output;
            }
            // Unrepaired lifecycle commentary is still the model's own answer
            // progress: release it before the terminal, matching the original
            // `release_buffered_lifecycle_message_chunks` on every completed
            // terminal (progress-loop, required-call and normal completion).
            let mut output = self.release_lifecycle();
            output.extend(self.deliver_generated(missing_tool_events));
            if self.codex {
                output.extend(self.deliver_frame(value));
            } else {
                output.push(Self::encode(&value));
            }
            return output;
        }

        if self.codex {
            let mut output = self.deliver_generated(missing_tool_events);
            match self.buffer_lifecycle(value) {
                LifecycleBuffer::Pass(value) => output.extend(self.deliver_frame(value)),
                LifecycleBuffer::Hold => {}
                LifecycleBuffer::Release(values) => {
                    for value in values {
                        output.extend(self.deliver_frame(value));
                    }
                }
            }
            output
        } else if rewritten || !missing_tool_events.is_empty() {
            let mut output = self.deliver_generated(missing_tool_events);
            output.push(Self::encode(&value));
            output
        } else {
            vec![
                original_text
                    .map(String::into_bytes)
                    .unwrap_or_else(|| Self::encode(&value)),
            ]
        }
    }

    pub(super) fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for value in self.web_search_adapter.finalize() {
            out.extend(self.push_decoded_value(value, None, false));
        }
        if let Some(rejoin) = self.fragments.as_mut() {
            let joined = rejoin.joined_count();
            let flushed = rejoin.flush();
            for value in flushed {
                out.extend(self.push_fed_value(value, None, true));
            }
            if joined > 0
                && let Some(app) = &self.app
            {
                app.activity.record(
                    "route-trace",
                    super::codex_contract::route_trace_from_context(
                        &self.trace_context,
                        "codex_responses_text_fragments_rejoined",
                        serde_json::json!({"joined_fragments": joined}),
                    ),
                );
            }
        }
        if !self.codex {
            out.extend(self.finish_image_generation_completion(
                "image generation output without response.completed",
            ));
            return out;
        }
        self.lifecycle_gate_pending = false;
        self.lifecycle_candidate = false;
        self.lifecycle_buffered.clear();
        let settled = self
            .transcript
            .as_mut()
            .map(TranscriptStream::finish)
            .unwrap_or_default();
        for value in settled {
            let value = self.shape_frame(value);
            let emitted = self.empty.feed(value);
            out.extend(self.emit_values(emitted));
        }
        let emitted = self.empty.finish();
        out.extend(self.emit_values(emitted));
        if let Some(workspace) = self.workspace_handoff.as_mut() {
            let released = workspace.release();
            out.extend(self.emit_phase_values(released));
        }
        if let Some(phase) = &mut self.phase {
            for value in phase.finish() {
                out.push(Self::encode(&value));
            }
        }
        out.extend(self.finish_image_generation_completion(
            "image generation output without response.completed",
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_request_is_retained_once_and_fallback_writes_are_isolated() {
        let request = std::sync::Arc::new(json!({
            "model": "Probe",
            "input": "synthetic request",
            "tools": [{"type": "image_generation"}]
        }));
        let weak = std::sync::Arc::downgrade(&request);
        let delivery = ResponsesDelivery::new(false, false).web_search_request(request.clone());
        let mut fallback = request.clone();
        assert!(std::sync::Arc::ptr_eq(
            &request,
            delivery.web_search_request.as_ref().unwrap(),
        ));
        assert!(std::sync::Arc::ptr_eq(&request, &fallback));
        super::super::image_generation::remember_image_generation_tool_unsupported_metadata(
            std::sync::Arc::make_mut(&mut fallback),
            "synthetic-deployment",
        );
        assert!(!std::sync::Arc::ptr_eq(&request, &fallback));
        assert!(
            super::super::image_generation::image_generation_tool_unsupported_metadata_keys(
                &request,
            )
            .is_empty()
        );
        assert!(
            super::super::image_generation::image_generation_tool_unsupported_metadata_keys(
                &fallback,
            )
            .contains("synthetic-deployment")
        );
        drop(request);
        drop(fallback);
        assert!(weak.upgrade().is_some());
        drop(delivery);
        assert!(weak.upgrade().is_none());
    }

    fn frame(value: Value) -> Vec<u8> {
        format!("data: {value}\n\n").into_bytes()
    }

    fn decode(frames: Vec<Vec<u8>>) -> Vec<Value> {
        frames
            .into_iter()
            .flat_map(|frame| replay::frame_json(&frame).into_iter().collect::<Vec<_>>())
            .collect()
    }

    fn image_generation_item(result: &str) -> Value {
        json!({
            "id":"ig_test",
            "type":"image_generation_call",
            "status":"completed",
            "result":result
        })
    }

    fn push_image_generation_item(delivery: &mut ResponsesDelivery, result: &str) -> Vec<Value> {
        let item = image_generation_item(result);
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.created",
            "response":{"id":"resp_image_test","status":"in_progress","output":[]}
        }))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":item
        })))));
        values
    }

    #[test]
    fn image_generation_output_without_completed_synthesizes_terminal() {
        let result = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let mut delivery = ResponsesDelivery::new(false, false);
        let _ = push_image_generation_item(&mut delivery, result);
        let values = decode(delivery.finish());
        assert_eq!(values.len(), 1, "{values:?}");
        assert_eq!(values[0]["type"], "response.completed");
        assert_eq!(values[0]["response"]["id"], "resp_image_test");
        assert_eq!(values[0]["response"]["status"], "completed");
        assert_eq!(values[0]["response"]["output"][0]["result"], result);
    }

    #[test]
    fn image_generation_completion_is_not_duplicated() {
        let result = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let item = image_generation_item(result);
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = push_image_generation_item(&mut delivery, result);
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{"id":"resp_image_test","status":"completed","output":[item]}
        })))));
        values.extend(decode(delivery.finish()));
        assert_eq!(
            values
                .iter()
                .filter(|value| value["type"] == "response.completed")
                .count(),
            1,
            "{values:?}"
        );
    }

    #[test]
    fn image_generation_failed_terminal_is_closed_once() {
        let result = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = push_image_generation_item(&mut delivery, result);
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.failed",
            "response":{
                "id":"resp_image_test",
                "status":"failed",
                "output":[],
                "error":{"type":"server_error","message":"upstream failed"}
            }
        })))));
        values.extend(decode(delivery.finish()));
        let completed = values
            .iter()
            .filter(|value| value["type"] == "response.completed")
            .count();
        assert_eq!(completed, 1, "{values:?}");
        assert!(
            !values
                .iter()
                .any(|value| value["type"] == "response.failed")
        );
    }

    #[test]
    fn image_generation_activity_without_valid_result_is_not_completed() {
        let mut delivery = ResponsesDelivery::new(false, false);
        let _ = push_image_generation_item(&mut delivery, "not-an-image");
        let values = decode(delivery.finish());
        assert!(values.is_empty(), "{values:?}");
    }

    #[test]
    fn wrapper_cleanup_survives_analysis_scratch_across_delta_boundaries() {
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.output_text.delta",
            "item_id":"msg_double",
            "delta":"[reasoning unavailable]<analysis>scratch</analysis>\n\n<sum"
        }))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.delta",
            "item_id":"msg_double",
            "delta":"mary>answer</summary>"
        })))));
        let text: String = values
            .iter()
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(text, "answer");
        assert!(!text.contains("</summary>"));
    }

    #[test]
    fn synthetic_whitespace_message_is_dropped_for_codex_responses() {
        let id = "msg_synthetic_space";
        let part = json!({"type":"output_text","text":" ","annotations":[],"logprobs":[]});
        let empty = json!({"id":id,"type":"message","role":"assistant","status":"completed","synthetic":true,"content":[part.clone()]});
        let answer = json!({"id":"msg_answer","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Checking the file.","annotations":[]}]});
        let call = json!({"id":"fc_check","type":"function_call","call_id":"call_check","name":"check","arguments":"{}","status":"completed"});
        let mut delivery = ResponsesDelivery::new(true, false);
        for value in [
            json!({"type":"response.output_item.added","output_index":0,"synthetic":true,"item":{"id":id,"type":"message","role":"assistant","status":"in_progress","phase":"commentary","content":[]}}),
            json!({"type":"response.content_part.added","item_id":id,"output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}),
            json!({"type":"response.content_part.done","item_id":id,"output_index":0,"content_index":0,"part":part}),
            json!({"type":"response.output_item.done","output_index":0,"item":empty}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_answer","output_index":1,"delta":"Checking the file."}),
            json!({"type":"response.output_item.done","output_index":1,"item":answer}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"id":"fc_check","type":"function_call","call_id":"call_check","name":"check","arguments":"","status":"in_progress"}}),
            json!({"type":"response.output_item.done","output_index":2,"item":call}),
            json!({"type":"response.completed","response":{"output":[answer,call],"output_text":"Checking the file."}}),
        ] {
            let _ = delivery.push(&frame(value));
        }
        let values = decode(delivery.finish());
        assert!(!values.iter().any(|value| {
            value.get("item_id").and_then(Value::as_str) == Some(id)
                || value
                    .get("item")
                    .and_then(|item| item.get("id"))
                    .and_then(Value::as_str)
                    == Some(id)
        }));
    }

    #[test]
    fn completed_response_usage_uses_the_measured_input_floor() {
        let mut delivery = ResponsesDelivery::new(false, false).input_token_floor(Some(500));
        let output = delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{
                "id":"resp_1",
                "status":"completed",
                "output":[],
                "usage":{
                    "input_tokens":100,
                    "input_tokens_details":{"cached_tokens":40,
                    "cache_write_tokens":10},
                    "output_tokens":20,
                    "output_tokens_details":{"reasoning_tokens":7},
                    "total_tokens":120
                }
            }
        })));
        let values = decode(output);
        assert_eq!(values.len(), 1);
        let usage = &values[0]["response"]["usage"];
        assert_eq!(usage["input_tokens"], 500);
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 440);
        assert_eq!(usage["total_tokens"], 520);
        assert_eq!(usage["output_tokens_details"]["reasoning_tokens"], 7);
    }

    fn message(id: &str, text: &str, phase: Option<&str>) -> Value {
        let mut value = json!({
            "id":id,
            "type":"message",
            "role":"assistant",
            "status":"completed",
            "content":[{"type":"output_text","text":text,"annotations":[]}]
        });
        if let Some(phase) = phase {
            value["phase"] = phase.into();
        }
        value
    }

    fn completed(output: Vec<Value>, end_turn: Option<bool>) -> Value {
        let mut response = json!({"id":"resp_1","status":"completed","output":output});
        if let Some(end_turn) = end_turn {
            response["end_turn"] = end_turn.into();
        }
        json!({"type":"response.completed","response":response})
    }

    fn printed_message_values(mut delivery: ResponsesDelivery, transcript: &str) -> Vec<Value> {
        let reasoning = json!({
            "id":"rs_printed",
            "type":"reasoning",
            "status":"completed",
            "summary":[{"type":"summary_text","text":"Checking tools."}]
        });
        let answer = message("msg_printed", transcript, None);
        let midpoint = transcript.len() / 2;
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp_printed"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_printed","type":"reasoning","status":"in_progress","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_printed","output_index":0,"summary_index":0,"delta":"Checking tools."}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning.clone()}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":&transcript[..midpoint]}),
            json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":&transcript[midpoint..]}),
            json!({"type":"response.output_item.done","output_index":1,"item":answer.clone()}),
            completed(vec![reasoning, answer], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        decode(output)
    }

    #[test]
    fn deepseek_text_answers_are_not_reclassified_by_their_wording() {
        for text in ["I'll inspect the logs now.", "我会先检查日志，再运行测试。"] {
            let response = completed(vec![message("msg-answer", text, None)], None);
            let mut delivery = ResponsesDelivery::new(true, false)
                .required_call(None, 0, "deepseek-v4.1-flash")
                .web_search_request(json!({
                    "tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"read_file"}]}]
                }));
            let values = decode(delivery.push(&frame(response)));
            let terminal = values.last().unwrap();
            assert_eq!(terminal["type"], "response.completed", "{text}");
            assert!(terminal["response"]["end_turn"].is_null(), "{text}");
            assert!(
                terminal["response"]["output"][0]["phase"].is_null(),
                "{text}"
            );
            assert_eq!(
                terminal["response"]["output"][0]["content"][0]["text"],
                text
            );
        }
    }

    #[test]
    fn deepseek_progress_respects_explicit_terminals_and_tool_calls() {
        let progress = message("msg-progress", "I'll inspect the logs now.", None);
        let mut commentary_progress = progress.clone();
        commentary_progress["phase"] = "commentary".into();
        let mut final_answer = progress.clone();
        final_answer["phase"] = "final_answer".into();
        let mut refusal = message("msg-refusal", "", None);
        refusal["content"] = json!([{"type":"refusal","refusal":"Cannot proceed."}]);
        let call = json!({"id":"fc_read","type":"function_call","name":"read_file","call_id":"read","arguments":"{}","status":"completed"});
        let mut failed = completed(vec![progress.clone()], None);
        failed["type"] = "response.failed".into();
        failed["response"]["status"] = "failed".into();
        failed["response"]["error"] = json!({"code":"server_error","message":"upstream failed"});
        for response in [
            completed(vec![progress.clone()], Some(true)),
            completed(vec![progress.clone()], Some(false)),
            completed(vec![final_answer], None),
            completed(vec![commentary_progress], Some(true)),
            completed(vec![progress.clone(), refusal], None),
            completed(vec![progress, call], None),
            failed,
        ] {
            let mut delivery = ResponsesDelivery::new(true, false)
                .required_call(None, 0, "deepseek-v4.1-flash")
                .web_search_request(json!({"tools":[{"type":"function","name":"read_file"}]}));
            let values = decode(delivery.push(&frame(response.clone())));
            let terminal = values.last().unwrap();
            assert_eq!(terminal["type"], response["type"]);
            for field in ["status", "output", "end_turn", "error"] {
                assert_eq!(
                    terminal["response"][field], response["response"][field],
                    "{field}: {response}"
                );
            }
        }
    }

    #[test]
    fn deepseek_progress_requires_available_automatic_tools() {
        let response = completed(
            vec![message("msg-answer", "I'll inspect the logs now.", None)],
            None,
        );
        let tools = json!([{"type":"function","name":"read_file"}]);
        for request in [
            json!({"tools":[]}),
            json!({"tools":tools,"tool_choice":"none"}),
            json!({"tools":tools,"tool_choice":{"type":"none"}}),
            json!({"tools":tools,"tool_choice":"auto","extra_body":{"tool_choice":"none"}}),
            json!({"tools":tools,"litellm_params":{"tool_choice":"none"}}),
        ] {
            let mut delivery = ResponsesDelivery::new(true, false)
                .required_call(None, 0, "deepseek-v4.1-flash")
                .web_search_request(request);
            let values = decode(delivery.push(&frame(response.clone())));
            let terminal = values.last().unwrap();
            assert!(terminal["response"]["end_turn"].is_null());
            assert!(terminal["response"]["output"][0]["phase"].is_null());
        }
    }

    #[test]
    fn deepseek_progress_stays_bounded_and_model_specific() {
        for (model, count, checkpoint) in [
            ("gpt-6.3-astra", 0, false),
            ("deepseek-v4.1-flash", 2, false),
            ("deepseek-v4.1-flash", 0, true),
        ] {
            let response = completed(
                vec![message("msg-answer", "I'll inspect the logs now.", None)],
                None,
            );
            let mut delivery = ResponsesDelivery::new(true, false)
                .required_call(None, count, model)
                .progress_loop_checkpoint(checkpoint)
                .web_search_request(json!({"tools":[{"type":"function","name":"read_file"}]}));
            let values = decode(delivery.push(&frame(response)));
            let terminal = values.last().unwrap();
            assert!(terminal["response"]["end_turn"].is_null());
            assert!(terminal["response"]["output"][0]["phase"].is_null());
        }
    }

    #[test]
    fn required_choice_turns_a_text_answer_into_open_commentary() {
        let mut delivery = ResponsesDelivery::new(true, true).required_call(
            Some("list_agents".into()),
            0,
            "Probe",
        );
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_answer","output_index":0,"delta":"final answer"}),
            json!({"type":"response.output_item.done","output_index":0,"item":message("msg_answer","final answer",None)}),
            completed(vec![message("msg_answer", "final answer", None)], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        for item in values.iter().filter(|value| {
            matches!(
                value["type"].as_str(),
                Some("response.output_item.added" | "response.output_item.done")
            ) && value["item"]["type"] == "message"
        }) {
            assert_eq!(item["item"]["phase"], "commentary", "{item}");
        }
        let terminal = values
            .iter()
            .find(|value| value["type"] == "response.completed")
            .expect("completed terminal");
        assert_eq!(terminal["response"]["status"], "completed");
        assert_eq!(terminal["response"]["end_turn"], false);
        let output = terminal["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert!(output.iter().all(|item| item["phase"] == "commentary"));
        assert_eq!(output[0]["content"][0]["text"], "final answer");
        assert_eq!(
            output[1]["content"][0]["text"],
            super::super::codex_contract::REQUIRED_CALL_CONTINUATION_MESSAGE
        );
    }

    #[test]
    fn required_choice_accepts_a_real_tool_call_and_an_already_open_commentary() {
        let call = json!({
            "id":"fc_1","type":"function_call","call_id":"call_1",
            "name":"list_agents","arguments":"{}","status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(
            Some("list_agents".into()),
            0,
            "Probe",
        );
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_note","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"delta":"Checking."}),
            json!({"type":"response.output_item.done","output_index":0,"item":message("msg_note","Checking.",None)}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"list_agents","arguments":"","status":"in_progress"}}),
            json!({"type":"response.output_item.done","output_index":1,"item":call}),
            completed(
                vec![message("msg_note", "Checking.", Some("commentary")), call],
                None,
            ),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values
            .iter()
            .find(|value| value["type"] == "response.completed")
            .unwrap();
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 2);
        assert!(terminal["response"].get("end_turn").is_none());

        let mut delivery = ResponsesDelivery::new(true, false).required_call(
            Some("wait_agent".into()),
            0,
            "Probe",
        );
        let encoded = frame(completed(
            vec![message("msg_wait", "Still running.", Some("commentary"))],
            Some(false),
        ));
        let values = decode(delivery.push(&encoded));
        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["response"]["output"].as_array().unwrap().len(), 1);
        assert_eq!(values[0]["response"]["end_turn"], false);
    }

    #[test]
    fn required_choice_exhausts_repeated_text_continuations() {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(
            Some("list_agents".into()),
            2,
            "Probe",
        );
        let mut output = delivery.push(&frame(completed(
            vec![message("msg_answer", "still only text", None)],
            None,
        )));
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values
            .iter()
            .find(|value| value["type"] == "response.failed")
            .expect("bounded terminal failure");
        assert!(
            terminal["response"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("resp_failed_"))
        );
        assert_eq!(terminal["response"]["model"], "Probe");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
        let message = terminal["response"]["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("Probe answered in text without making `list_agents`"));
    }

    #[test]
    fn unrepaired_lifecycle_transcript_streams_model_commentary() {
        let transcript = r#"[{"name":"exec_command","parameters":{"cmd":"ls"}}]"#;
        for with_reasoning in [false, true] {
            let mut delivery = ResponsesDelivery::new(true, false)
                .required_call(Some("list_agents".into()), 0, "Probe")
                .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]));
            let answer = message("msg-answer", transcript, None);
            let mut events =
                vec![json!({"type":"response.created","response":{"id":"resp-answer"}})];
            let mut output_items = Vec::new();
            let message_index = if with_reasoning {
                let reasoning = json!({
                    "id":"rs-reasoning","type":"reasoning","status":"completed",
                    "summary":[{"type":"summary_text","text":"thinking"}]
                });
                output_items.push(reasoning.clone());
                events.extend([
                    json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs-reasoning","type":"reasoning","status":"in_progress","summary":[]}}),
                    json!({"type":"response.reasoning_summary_text.delta","item_id":"rs-reasoning","output_index":0,"summary_index":0,"delta":"thinking"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                ]);
                1
            } else {
                0
            };
            output_items.push(answer.clone());
            events.extend([
                json!({"type":"response.output_item.added","output_index":message_index,"item":{"id":"msg-answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":message_index,"content_index":0,"delta":transcript}),
                json!({"type":"response.output_item.done","output_index":message_index,"item":answer}),
                json!({"type":"response.completed","response":{"id":"resp-answer","status":"completed","output":output_items}}),
            ]);
            let mut output = Vec::new();
            for event in events {
                output.extend(delivery.push(&frame(event)));
            }
            output.extend(delivery.finish());
            let values = decode(output);
            let terminal = values
                .iter()
                .find(|value| value["type"] == "response.completed")
                .expect("completed terminal");
            assert_eq!(terminal["response"]["end_turn"], false);
            let deltas: String = values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(deltas, transcript);
            let message_frames: Vec<&Value> = values
                .iter()
                .filter(|value| {
                    matches!(
                        value["type"].as_str(),
                        Some("response.output_item.added" | "response.output_item.done")
                    ) && value["item"]["id"] == "msg-answer"
                })
                .collect();
            assert_eq!(
                message_frames
                    .iter()
                    .map(|value| value["type"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["response.output_item.added", "response.output_item.done"]
            );
            assert!(
                message_frames
                    .iter()
                    .all(|value| value["item"]["phase"] == "commentary")
            );
            assert!(
                terminal["response"]["output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| {
                        item["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["text"]
                                    == super::super::codex_contract::REQUIRED_CALL_CONTINUATION_MESSAGE
                            })
                        })
                    })
            );
        }
    }

    #[test]
    fn nonempty_list_agents_transcript_streams_before_failed_terminal() {
        let transcript = r#"[{"name":"list_agents","parameters":{"extra":true}}]"#;
        let answer = message("msg-answer", transcript, None);
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("list_agents".into()), 2, "Probe")
            .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-answer"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":0,"content_index":0,"delta":transcript}),
            json!({"type":"response.output_item.done","output_index":0,"item":answer.clone()}),
            completed(vec![answer], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let deltas: String = values
            .iter()
            .filter(|value| value["type"] == "response.output_text.delta")
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(deltas, transcript);
        let terminal = values
            .iter()
            .find(|value| value["type"] == "response.failed")
            .expect("failed terminal");
        assert_eq!(terminal["response"]["status"], "failed");
        assert!(
            values
                .iter()
                .all(|value| value["type"] != "response.completed")
        );
        assert!(
            terminal["response"]["output"]
                .as_array()
                .is_none_or(|output| output.iter().all(|item| item["type"] != "function_call"))
        );
        assert!(
            values
                .iter()
                .all(|value| value["item"]["type"] != "function_call")
        );
    }

    #[test]
    fn pending_lifecycle_gate_releases_held_frames_before_terminal() {
        let answer = message("msg-answer", "late answer", None);
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("list_agents".into()), 0, "Probe")
            .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-answer","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            completed(vec![answer], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let added = values
            .iter()
            .position(|value| {
                value["type"] == "response.output_item.added" && value["item"]["id"] == "msg-answer"
            })
            .expect("held item frame should be released before the terminal");
        let terminal = values
            .iter()
            .position(|value| value["type"] == "response.completed")
            .expect("completed terminal");
        assert!(added < terminal);
        assert_eq!(values[added]["item"]["phase"], "commentary");
    }

    #[test]
    fn completed_commentary_after_progress_checkpoint_stops_replay() {
        let answer = message("msg-loop", "已完成核验。", Some("commentary"));
        let mut delivery = ResponsesDelivery::new(false, false)
            .required_call(None, 2, "Probe")
            .progress_loop_checkpoint(true);
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-loop"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-loop","type":"message","role":"assistant","status":"in_progress","phase":"commentary","content":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg-loop","delta":"已完成核验。"}),
            json!({"type":"response.output_item.done","output_index":0,"item":answer.clone()}),
            json!({"type":"response.completed","response":{"id":"resp-loop","status":"completed","output":[answer]}}),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(
            values
                .iter()
                .filter_map(|value| value["delta"].as_str())
                .collect::<String>(),
            "已完成核验。"
        );
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert!(
            terminal["response"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("resp_failed_"))
        );
        assert_eq!(terminal["response"]["model"], "Probe");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
        let text = terminal["response"]["error"]["message"].as_str().unwrap();
        assert!(
            text.starts_with("Probe continued returning progress-only commentary"),
            "{text}"
        );
        assert!(
            values
                .iter()
                .all(|value| value["type"] != "response.completed")
        );
    }

    #[test]
    fn progress_checkpoint_alone_stops_completed_commentary() {
        let answer = message("msg-loop", "still waiting", Some("commentary"));
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("list_agents".into()), 0, "Probe")
            .progress_loop_checkpoint(true);
        let output = delivery.push(&frame(completed(vec![answer], None)));
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
        assert!(
            terminal["response"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("progress-only commentary")
        );
    }

    #[test]
    fn progress_loop_failure_runs_before_printed_transcript_recovery() {
        let transcript = r#"[{"name":"list_agents","parameters":{}}]"#;
        let answer = message("msg-printed", transcript, Some("commentary"));
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("list_agents".into()), 2, "Probe")
            .progress_loop_checkpoint(true)
            .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp_1"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg-printed","type":"message","role":"assistant","status":"in_progress","phase":"commentary","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg-printed","output_index":0,"delta":transcript}),
            json!({"type":"response.output_item.done","output_index":0,"item":answer.clone()}),
            completed(vec![answer], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(
            values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect::<String>(),
            transcript
        );
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert!(
            values
                .iter()
                .all(|value| value["item"]["type"] != "function_call")
        );
    }

    #[test]
    fn ordinary_final_answer_keeps_its_upstream_shape() {
        let mut delivery = ResponsesDelivery::new(true, false);
        let output = delivery.push(&frame(completed(
            vec![message("msg_answer", "final answer", None)],
            None,
        )));
        let values = decode(output);
        assert_eq!(values[0]["response"]["output"].as_array().unwrap().len(), 1);
        assert!(values[0]["response"]["output"][0].get("phase").is_none());
        assert!(values[0]["response"].get("end_turn").is_none());
    }

    #[test]
    fn printed_lifecycle_transcript_after_reasoning_becomes_a_real_call() {
        let printed = r#"[{"name":"list_agents","parameters":{}}]"#;
        let reasoning = json!({
            "id":"rs_1","type":"reasoning","status":"completed",
            "summary":[{"type":"summary_text","text":"Checking agents."}]
        });
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("list_agents".into()), 0, "Probe")
            .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","status":"in_progress","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","output_index":0,"summary_index":0,"delta":"Checking agents."}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning.clone()}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":"[{\"name\":\"list_agents\","}),
            json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":1,"delta":"\"parameters\":{}}]"}),
            json!({"type":"response.output_item.done","output_index":1,"item":message("msg_printed", printed, None)}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[reasoning,message("msg_printed", printed, None)]}}),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let encoded = values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!encoded.contains("parameters"), "{encoded}");
        let added = values
            .iter()
            .find(|event| {
                event["type"] == "response.output_item.added"
                    && event["item"]["type"] == "function_call"
            })
            .expect("synthetic call start");
        assert_eq!(added["item"]["name"], "list_agents");
        let terminal = values
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(terminal["response"]["end_turn"], false);
        let tail = terminal["response"]["output"].as_array().unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0]["type"], "reasoning");
        assert_eq!(tail[1]["type"], "function_call");
        assert_eq!(
            tail[1]["call_id"].as_str().unwrap().split('_').next(),
            Some("call")
        );
        assert!(terminal["response"].get("output_text").is_none());
    }

    #[test]
    fn malformed_or_multi_entry_printed_transcript_stays_text() {
        let printed =
            r#"[{"name":"list_agents","parameters":{}},{"name":"wait_agent","parameters":{}}]"#;
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("required".into()), 0, "Probe")
            .lifecycle_recovery(HashSet::from([
                "list_agents".to_owned(),
                "wait_agent".to_owned(),
            ]));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_printed","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_printed","output_index":0,"delta":printed}),
            json!({"type":"response.output_item.done","output_index":0,"item":message("msg_printed", printed, None)}),
            completed(vec![message("msg_printed", printed, None)], None),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert!(values.iter().any(|event| {
            event["type"] == "response.output_text.delta" && event["delta"] == printed
        }));
        let terminal = values
            .iter()
            .find(|event| event["type"] == "response.completed")
            .unwrap();
        assert_eq!(terminal["response"]["end_turn"], false);
        let output = terminal["response"]["output"].as_array().unwrap();
        assert!(output.iter().all(|item| item["type"] != "function_call"));
        assert!(
            output
                .iter()
                .filter(|item| item["type"] == "message")
                .all(|item| item["phase"] == "commentary")
        );
    }

    #[test]
    fn recovered_followup_keeps_the_exact_target_and_message_arguments() {
        let printed = r#"[{"name":"followup_task","parameters":{"target":"/root/audit","message":"继续核对"}}]"#;
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("followup_task".into()), 1, "Probe")
            .lifecycle_recovery(HashSet::from(["followup_task".to_owned()]));
        delivery.lifecycle_candidate = true;
        let terminal = completed(vec![message("msg_printed", printed, None)], None);
        let (_, done, recovered) = delivery
            .recovered_lifecycle_terminal(&terminal)
            .expect("followup transcript should recover");
        assert_eq!(done["item"]["name"], "followup_task");
        assert_eq!(
            serde_json::from_str::<Value>(done["item"]["arguments"].as_str().unwrap()).unwrap(),
            json!({"target":"/root/audit","message":"继续核对"})
        );
        assert_eq!(
            recovered["response"]["output"][0]["call_id"],
            done["item"]["call_id"]
        );

        let missing_message = r#"[{"name":"followup_task","parameters":{"target":"/root/audit"}}]"#;
        assert!(
            delivery
                .recovered_lifecycle_terminal(&completed(
                    vec![message("msg_printed", missing_message, None)],
                    None,
                ))
                .is_none()
        );
    }

    #[test]
    fn textual_tool_search_transcript_is_recovered_under_required_barrier() {
        let transcript = r#"[

  {  "name": "tool_search",
    "parameters": {"query":"goal progress update", "limit": 8}

  }
]"#;
        let delivery = ResponsesDelivery::new(true, false)
            .required_call(Some("required".into()), 0, "Probe")
            .tool_search_recovery(true);
        let values = printed_message_values(delivery, transcript);
        assert!(
            values
                .iter()
                .all(|value| value["type"] != "response.output_text.delta")
        );
        let call_events: Vec<&Value> = values
            .iter()
            .filter(|value| value["item"]["type"] == "tool_search_call")
            .collect();
        assert_eq!(
            call_events
                .iter()
                .map(|value| value["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["response.output_item.added", "response.output_item.done"]
        );
        let added = call_events[0];
        let done = call_events[1];
        assert_eq!(added["item"]["status"], "in_progress");
        assert_eq!(done["item"]["status"], "completed");
        assert_eq!(done["item"]["execution"], "client");
        assert!(
            done["item"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("tsc_recovered_"))
        );
        assert!(
            done["item"]["call_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("call_recovered_"))
        );
        assert_eq!(
            done["item"]["arguments"],
            json!({"query":"goal progress update","limit":8})
        );
        let terminal = values
            .iter()
            .find(|value| value["type"] == "response.completed")
            .expect("recovered terminal");
        assert_eq!(terminal["response"]["end_turn"], false);
        let output = terminal["response"]["output"].as_array().unwrap();
        assert!(output.iter().all(|item| item["type"] != "message"));
        assert_eq!(output[1]["type"], "tool_search_call");
        assert_eq!(output[1]["arguments"], done["item"]["arguments"]);
    }

    #[test]
    fn invalid_or_ungated_tool_search_transcripts_stream_as_commentary() {
        let invalid = [
            r#"[{"name":"tool_search","parameters":{}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"   "}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"x","extra":true}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"x","limit":0}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"x","limit":1.5}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"x","query":"y"}}]"#,
            r#"[{"name":"tool_search","parameters":{"query":"x"}},{"name":"tool_search","parameters":{"query":"y"}}]"#,
        ];
        for transcript in invalid {
            let delivery = ResponsesDelivery::new(true, false)
                .required_call(Some("required".into()), 0, "Probe")
                .tool_search_recovery(true);
            let values = printed_message_values(delivery, transcript);
            assert!(
                values
                    .iter()
                    .all(|value| value["item"]["type"] != "tool_search_call"),
                "{transcript}"
            );
            let deltas: String = values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(deltas, transcript);
        }

        let transcript =
            r#"[{"name":"tool_search","parameters":{"query":"goal progress update"}}]"#;
        for delivery in [
            ResponsesDelivery::new(true, false)
                .required_call(Some("list_agents".into()), 0, "Probe")
                .lifecycle_recovery(HashSet::from(["list_agents".to_owned()]))
                .tool_search_recovery(true),
            ResponsesDelivery::new(true, false)
                .required_call(Some("required".into()), 0, "Probe")
                .tool_search_recovery(false),
        ] {
            let values = printed_message_values(delivery, transcript);
            assert!(
                values
                    .iter()
                    .all(|value| value["item"]["type"] != "tool_search_call")
            );
            let deltas: String = values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(deltas, transcript);
        }
    }

    #[test]
    fn item_cap_with_streamed_text_closes_as_commentary_to_continue() {
        let answered = "the answer, written out at length. ".repeat(20);
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-cap"}}),
            json!({"type":"response.output_text.delta","delta":answered}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-cap",
                    "object":"response",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_messages"},
                    "usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18},
                    "output":[{"type":"reasoning","id":"rs_1","status":"incomplete"}]
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(values.last().unwrap()["type"], "response.completed");
        let response = &values.last().unwrap()["response"];
        assert_eq!(response["id"], "resp-cap");
        assert_eq!(response["status"], "completed");
        assert!(response.get("incomplete_details").is_none());
        assert_eq!(response["usage"]["input_tokens"], 11);
        assert_eq!(
            response["usage"]["input_tokens_details"]["cached_tokens"],
            0
        );
        assert_eq!(response["usage"]["output_tokens"], 7);
        assert_eq!(
            response["usage"]["output_tokens_details"]["reasoning_tokens"],
            0
        );
        assert_eq!(response["usage"]["total_tokens"], 18);
        let messages: Vec<&Value> = response["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "message")
            .collect();
        assert!(!messages.is_empty());
        assert!(messages.iter().all(|item| item["phase"] == "commentary"));
        let text = messages[0]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with(answered.trim()),
            "unexpected continuation text: {text:?}"
        );
        assert!(text.contains(super::responses_terminal::ITEM_CAP_CONTINUATION_TEXT));
    }

    #[test]
    fn bare_item_cap_returns_a_continuation_step() {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-bare-cap"}}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-bare-cap",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_messages"},
                    "output":[]
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["id"], "resp-bare-cap");
        assert_eq!(terminal["response"]["end_turn"], false);
        assert_eq!(
            terminal["response"]["output"][0]["content"][0]["text"],
            super::responses_terminal::ITEM_CAP_CONTINUATION_TEXT
        );
    }

    #[test]
    fn second_item_cap_after_progress_checkpoint_stops_the_replay() {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 2, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-cap-loop"}}),
            json!({"type":"response.output_text.delta","delta":"still waiting"}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-cap-loop",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_messages"},
                    "output":[{"type":"reasoning","id":"rs-loop"}]
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
        assert!(
            terminal["response"]["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("progress-only commentary"))
        );
    }

    #[test]
    fn item_cap_checkpoint_alone_keeps_the_continuation_step() {
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "Probe")
            .progress_loop_checkpoint(true);
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-cap-checkpoint"}}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-cap-checkpoint",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_messages"},
                    "output":[]
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(values.last().unwrap()["type"], "response.completed");
        assert_eq!(values.last().unwrap()["response"]["end_turn"], false);
    }

    #[test]
    fn item_cap_with_completed_tool_and_progress_message_still_stops() {
        let commentary = message("msg-progress", "Still working.", Some("commentary"));
        let call = json!({
            "id":"call_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 2, "Probe");
        let mut output = delivery.push(&frame(json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp-cap-tool-progress",
                "status":"incomplete",
                "incomplete_details":{"reason":"max_messages"},
                "output":[commentary,call]
            }
        })));
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
    }

    #[test]
    fn item_cap_tool_snapshot_emits_missing_tool_events() {
        let commentary = message("msg-commentary", "Checking.", Some("commentary"));
        let call = json!({
            "id":"call_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{\"cmd\":\"pwd\"}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-terminal-tool-cap"}}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-terminal-tool-cap",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_messages"},
                    "output":[commentary.clone(),call.clone()]
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let added = values
            .iter()
            .position(|value| {
                value["type"] == "response.output_item.added"
                    && value["item"]["type"] == "function_call"
                    && value["item"]["call_id"] == "call_exec"
            })
            .expect("missing tool added event");
        let done = values
            .iter()
            .position(|value| {
                value["type"] == "response.output_item.done"
                    && value["item"]["type"] == "function_call"
                    && value["item"]["call_id"] == "call_exec"
            })
            .expect("missing tool done event");
        let completed_index = values
            .iter()
            .position(|value| value["type"] == "response.completed")
            .unwrap();
        assert_eq!(values[added]["item"]["status"], "in_progress");
        assert!(added < done && done < completed_index);
        assert_eq!(
            values[completed_index]["response"]["output"],
            json!([commentary, call])
        );
    }

    #[test]
    fn output_limit_continues_only_unfinished_codex_commentary() {
        let progress = message("msg-progress", "Checking.", Some("commentary"));
        let mut cut = json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp-progress","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[progress]
            }
        });
        let terminal = |mut delivery: ResponsesDelivery, event: &Value| {
            let mut out = delivery.push(&frame(event.clone()));
            out.extend(delivery.finish());
            decode(out).pop().unwrap()
        };
        let codex = || ResponsesDelivery::new(true, true).required_call(None, 0, "Probe");
        let live = terminal(codex(), &cut);
        assert_eq!(live["response"]["end_turn"], false);
        assert_eq!(live["response"]["output"], cut["response"]["output"]);
        for delivery in [ResponsesDelivery::new(false, false), codex().compact(true)] {
            assert!(terminal(delivery, &cut)["response"]["end_turn"].is_null());
        }
        let repeated = terminal(codex().progress_loop_checkpoint(true), &cut);
        assert_eq!(repeated["type"], "response.failed");
        assert_eq!(repeated["response"]["error"]["code"], "invalid_prompt");

        cut["response"]["end_turn"] = true.into();
        assert_eq!(terminal(codex(), &cut)["response"]["end_turn"], true);
        cut["response"].as_object_mut().unwrap().remove("end_turn");
        for item in [
            message("msg-answer", "Done.", Some("final_answer")),
            message("msg-answer", "Done.", None),
            json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":"note","arguments":"{}"}),
        ] {
            cut["response"]["output"] = json!([progress, item]);
            let result = terminal(codex(), &cut);
            assert_eq!(result["type"], "response.completed");
            assert!(result["response"]["end_turn"].is_null());
        }
    }

    #[test]
    fn only_explicit_progress_requires_another_step() {
        for phase in ["commentary", "final_answer"] {
            let mut delivery = ResponsesDelivery::new(true, true);
            let event = completed(vec![message("msg", "same", Some(phase))], None);
            let values = decode(delivery.push(&frame(event)));
            let response = &values.last().unwrap()["response"];
            assert_eq!(response["end_turn"] == false, phase == "commentary");
        }
    }

    #[test]
    fn browser_completion_marker_keeps_codex_turn_open_for_the_final_answer() {
        let marker = r#"::browser-complete{title="Finished the lookup"}"#;
        let item = message("msg-browser", marker, Some("commentary"));
        let mut delivery = ResponsesDelivery::new(true, true).required_call(None, 0, "Probe");
        let mut output = delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{
                "id":"resp-browser",
                "status":"completed",
                "output":[item]
            }
        })));
        output.extend(delivery.finish());
        let terminal = decode(output).pop().unwrap();
        assert_eq!(terminal["response"]["end_turn"], false);
        assert_eq!(
            terminal["response"]["output"][0]["content"][0]["text"],
            marker
        );
    }

    #[test]
    fn output_limit_incomplete_with_output_completes_without_retry() {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = delivery.push(&frame(json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp-original",
                "object":"response",
                "status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[{
                    "id":"msg-summary",
                    "type":"message",
                    "status":"incomplete",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":"Compaction summary is usable.","annotations":[]}]
                }]
            }
        })));
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(values.len(), 1);
        let completed = &values[0];
        assert_eq!(completed["type"], "response.completed");
        assert_eq!(completed["response"]["id"], "resp-original");
        assert_eq!(completed["response"]["status"], "completed");
        assert!(completed["response"].get("incomplete_details").is_none());
        assert_eq!(completed["response"]["output"][0]["status"], "completed");
    }

    #[test]
    fn output_limit_below_the_client_budget_fails_with_retryable_message() {
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "Probe")
            .output_budget(Some(393216));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-cut"}}),
            json!({"type":"response.output_text.delta","delta":"Plan, part one. "}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-cut",
                    "object":"response",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "output":[{
                        "id":"msg-cut",
                        "type":"message",
                        "status":"incomplete",
                        "role":"assistant",
                        "content":[{"type":"output_text","text":"Plan, part one. ","annotations":[]}]
                    }],
                    "usage":{"input_tokens":44459,"output_tokens":1770,"total_tokens":46229}
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert!(
            values
                .iter()
                .all(|value| value["type"] != "response.completed")
        );
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(
            terminal["response"]["error"]["code"],
            "upstream_stream_incomplete"
        );
        assert!(
            terminal["response"]["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("ended without"))
        );
    }

    #[test]
    fn output_limit_spent_on_reasoning_is_not_completed() {
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "Probe")
            .output_budget(Some(12459));
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-thinking"}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"rs-thinking","output_index":0,"summary_index":0,"delta":"Weighing the two options."}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-thinking",
                    "status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "output":[
                        {"id":"rs-thinking","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"Weighing the two options."}]},
                        {"id":"msg-thinking","type":"message","status":"incomplete","role":"assistant","content":[{"type":"output_text","text":"","annotations":[]}]}
                    ],
                    "usage":{"input_tokens":480000,"output_tokens":12459,"total_tokens":492459}
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert!(
            values
                .iter()
                .all(|value| value["type"] != "response.completed")
        );
        assert_eq!(values.last().unwrap()["type"], "response.failed");
    }

    #[test]
    fn output_limit_error_message_after_text_completes() {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-original"}}),
            json!({"type":"response.output_text.delta","delta":"Partial summary that Codex can store."}),
            json!({
                "type":"response.failed",
                "response":{
                    "id":"resp-original",
                    "status":"failed",
                    "error":{"message":"stream disconnected before completion: Incomplete response returned, reason: max_output_tokens"}
                }
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["id"], "resp-original");
        assert_eq!(terminal["response"]["status"], "completed");
        assert_eq!(
            terminal["response"]["output"][0]["content"][0]["text"],
            "Partial summary that Codex can store."
        );
    }

    #[test]
    fn output_limit_after_a_completed_tool_call_keeps_the_call() {
        let call = json!({
            "id":"call_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{\"cmd\":\"pwd\"}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-original"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":call.clone()}),
            json!({"type":"response.failed","response":{"id":"resp-original","status":"failed","error":{"message":"Incomplete response returned, reason: max_output_tokens"}}}),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"], json!([call]));
    }

    #[test]
    fn codex_output_limit_mid_tool_call_streams_smaller_call_continuation() {
        let usage = json!({"input_tokens":50,"output_tokens":128,"total_tokens":178});
        for (kind, field, delta_event, prefix) in [
            (
                "function_call",
                "arguments",
                "response.function_call_arguments.delta",
                "{\"sample\":\"unfinished",
            ),
            (
                "custom_tool_call",
                "input",
                "response.custom_tool_call_input.delta",
                "first line of a note",
            ),
        ] {
            for mirrored in [false, true] {
                let mut delivery = ResponsesDelivery::new(true, false)
                    .required_call(None, 0, "Probe")
                    .output_budget(Some(128));
                let item = json!({
                    "id":"item-cut","call_id":"call-cut","type":kind,"name":"note"
                });
                let mut partial = item.clone();
                partial["status"] = "incomplete".into();
                partial[field] = prefix.into();
                let mut opening = item.clone();
                opening["status"] = "in_progress".into();
                opening[field] = "".into();
                let mut events = vec![
                    json!({"type":"response.created","response":{"id":"resp-budget"}}),
                    json!({
                        "type":"response.output_item.added","output_index":0,
                        "item":opening
                    }),
                    json!({
                        "type":delta_event,"output_index":0,"item_id":"item-cut","delta":prefix
                    }),
                ];
                if mirrored {
                    events.push(json!({
                        "type":format!("{}.done", delta_event.trim_end_matches(".delta")),
                        "output_index":0,"item_id":"item-cut",field:prefix
                    }));
                    events.push(json!({
                        "type":"response.output_item.done","output_index":0,"item":partial.clone()
                    }));
                }
                events.push(json!({
                    "type":"response.incomplete",
                    "response":{
                        "id":"resp-budget","status":"incomplete","usage":usage,
                        "incomplete_details":{"reason":"max_output_tokens"},
                        "output":if mirrored {
                            vec![partial.clone()]
                        } else {
                            vec![json!({"type":"reasoning","summary":[]})]
                        }
                    }
                }));
                let mut output = Vec::new();
                for event in events {
                    output.extend(delivery.push(&frame(event)));
                }
                output.extend(delivery.finish());
                let values = decode(output);
                let terminal = values.last().unwrap();
                assert_eq!(terminal["type"], "response.completed");
                let response = &terminal["response"];
                assert_eq!(response["id"], "resp-budget");
                assert_eq!(response["end_turn"], false);
                assert_eq!(response["usage"]["output_tokens"], 128);
                assert!(response.get("incomplete_details").is_none());
                assert!(
                    response["output"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|item| item["type"] != kind)
                );
                let continuation = response["output"].as_array().unwrap().last().unwrap();
                assert_eq!(continuation["phase"], "commentary");
                let done: Vec<_> = values
                    .iter()
                    .filter(|event| event["type"] == "response.output_item.done")
                    .collect();
                assert_eq!(
                    done,
                    vec![&json!({
                        "type":"response.output_item.done","output_index":1,"item":continuation
                    })]
                );
                let streamed: String = values
                    .iter()
                    .filter(|event| event["type"] == "response.output_text.delta")
                    .filter_map(|event| event["delta"].as_str())
                    .collect();
                assert_eq!(streamed, continuation["content"][0]["text"]);
                assert!(streamed.contains("smaller calls"));
            }
        }
    }

    #[test]
    fn codex_output_limit_keeps_first_call_once_and_drops_second() {
        let complete = json!({
            "id":"fc-read","call_id":"call-read","type":"function_call",
            "name":"read","arguments":"{\"page\":1}","status":"completed"
        });
        let partial = json!({
            "id":"ct-cut","call_id":"call-cut","type":"custom_tool_call",
            "name":"note","input":"unfinished","status":"incomplete"
        });
        for first in ["done", "added", "snapshot", "snapshot_after_added"] {
            let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
            let mut events = vec![json!({
                "type":"response.created","response":{"id":"resp-many"}
            })];
            if first != "snapshot" {
                let mut opening = complete.clone();
                opening["arguments"] = "".into();
                opening["status"] = "in_progress".into();
                events.push(json!({
                    "type":"response.output_item.added","output_index":0,"item":opening
                }));
                if first == "done" {
                    events.push(json!({
                        "type":"response.output_item.done","output_index":0,"item":complete.clone()
                    }));
                }
                if first != "snapshot_after_added" {
                    let mut second = partial.clone();
                    second["input"] = "".into();
                    second["status"] = "in_progress".into();
                    events.push(json!({
                        "type":"response.output_item.added","output_index":1,"item":second
                    }));
                    events.push(json!({
                        "type":"response.custom_tool_call_input.delta","output_index":1,
                        "item_id":"ct-cut","delta":"unfinished"
                    }));
                }
            }
            events.push(json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-many","status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "output":[complete.clone(),partial.clone()]
                }
            }));
            let mut output = Vec::new();
            for event in events {
                output.extend(delivery.push(&frame(event)));
            }
            output.extend(delivery.finish());
            let values = decode(output);
            let terminal = values.last().unwrap();
            assert_eq!(terminal["type"], "response.completed");
            assert_eq!(terminal["response"]["end_turn"], false);
            assert_eq!(terminal["response"]["output"], json!([complete]));
            let done: Vec<_> = values
                .iter()
                .filter(|event| event["type"] == "response.output_item.done")
                .map(|event| event["item"].clone())
                .collect();
            assert_eq!(done, vec![complete.clone()]);
            let added = values
                .iter()
                .filter(|event| event["type"] == "response.output_item.added")
                .filter(|event| event["item"]["id"] == "fc-read")
                .count();
            assert_eq!(added, 1);
        }
    }

    #[test]
    fn codex_output_limit_snapshot_without_streamed_call_completes_as_tool_cut() {
        let partial = json!({
            "id":"ct-cut","call_id":"call-cut","type":"custom_tool_call",
            "name":"note","input":"unfinished","status":"incomplete"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = delivery.push(&frame(json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp-snapshot","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[partial]
            }
        })));
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["end_turn"], false);
        assert_eq!(terminal["response"]["output"][0]["phase"], "commentary");
        assert_eq!(
            terminal["response"]["output"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("smaller calls"),
            true
        );
        assert_eq!(values[0]["type"], "response.output_item.added");
        assert_eq!(values[0]["output_index"], 0);
    }

    #[test]
    fn codex_output_limit_drops_mirrored_incomplete_done_and_uses_observed_index() {
        let complete = json!({
            "id":"fc-read","call_id":"call-read","type":"function_call",
            "name":"read","arguments":"{\"page\":1}","status":"completed"
        });
        let partial = json!({
            "id":"ct-cut","call_id":"call-cut","type":"custom_tool_call",
            "name":"note","input":"unfinished","status":"incomplete"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut values = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-index"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":complete.clone()}),
            json!({"type":"response.output_item.done","output_index":3,"item":partial}),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-index","status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "output":[complete]
                }
            }),
        ] {
            values.extend(decode(delivery.push(&frame(event))));
        }
        values.extend(decode(delivery.finish()));
        assert!(!values.iter().any(|event| {
            event["type"] == "response.output_item.done" && event["item"]["id"] == "ct-cut"
        }));
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"], json!([complete]));
        assert_eq!(
            values[values.len() - 2]["type"],
            "response.output_item.done"
        );
        assert_eq!(values[values.len() - 2]["item"]["id"], "fc-read");

        let mut partial_only = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let item = json!({
            "type":"response.output_item.done","output_index":2,
            "item":{"id":"ct-cut-only","type":"custom_tool_call","status":"incomplete",
                    "name":"note","input":"unfinished"}
        });
        assert!(decode(partial_only.push(&frame(item))).is_empty());

        let mut renumber = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        for event in [
            json!({"type":"response.created","response":{"id":"resp-index-zero"}}),
            json!({
                "type":"response.output_item.added","output_index":1,
                "item":{"id":"fc-cut-only","type":"function_call","status":"in_progress",
                        "name":"read","arguments":""}
            }),
            json!({
                "type":"response.incomplete",
                "response":{
                    "id":"resp-index-zero","status":"incomplete",
                    "incomplete_details":{"reason":"max_output_tokens"},
                    "output":[]
                }
            }),
        ] {
            let is_terminal = event["type"] == "response.incomplete";
            let values = decode(renumber.push(&frame(event)));
            if is_terminal {
                let terminal = values.last().unwrap();
                let continuation = terminal["response"]["output"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap();
                assert_eq!(continuation["type"], "message");
                let done = values.iter().find(|event| {
                    event["type"] == "response.output_item.done"
                        && event["item"]["type"] == "message"
                });
                assert_eq!(done.unwrap()["output_index"], 1);
            }
        }
    }

    #[test]
    fn codex_output_limit_is_scoped_to_codex_tool_cuts() {
        let partial = json!({
            "id":"fc-cut","call_id":"call-cut","type":"function_call",
            "name":"read","arguments":"{}","status":"incomplete"
        });
        let terminal = json!({
            "type":"response.incomplete",
            "response":{
                "id":"resp-generic","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "usage":{"output_tokens":50},
                "output":[partial]
            }
        });
        let mut generic = ResponsesDelivery::new(false, false).required_call(None, 0, "Probe");
        let values = decode(generic.push(&frame(terminal.clone())));
        assert_eq!(values.last().unwrap()["type"], "response.completed");
        assert!(values.last().unwrap()["response"].get("end_turn").is_none());

        let mut codex = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "Probe")
            .output_budget(Some(128));
        let values = decode(codex.push(&frame(terminal)));
        assert_eq!(values.last().unwrap()["type"], "response.completed");
        assert_eq!(values.last().unwrap()["response"]["end_turn"], false);
    }

    #[test]
    fn named_failure_after_a_completed_tool_call_still_returns_the_call() {
        let call = json!({
            "id":"call_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{\"cmd\":\"pwd\"}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-original"}}),
            json!({"type":"response.output_item.done","output_index":0,"item":call.clone()}),
            json!({"type":"response.failed","response":{"id":"resp-original","status":"failed","error":{"message":"terminal event before response.completed"}}}),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"], json!([call]));
    }

    #[test]
    fn legacy_response_completed_is_delivered_as_a_terminal() {
        let mut delivery = ResponsesDelivery::new(true, false);
        let answer = message("msg-legacy", "legacy answer", Some("final_answer"));
        let legacy = json!({
            "type":"response",
            "response":{"id":"resp-legacy","status":"completed","output":[answer]}
        });
        let mut output = delivery.push(&frame(legacy.clone()));
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(values, vec![legacy]);
    }

    #[test]
    fn progress_loop_does_not_reject_a_completed_tool_call() {
        let call = json!({
            "id":"call_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(false, false)
            .required_call(None, 2, "Probe")
            .progress_loop_checkpoint(true);
        let event = completed(
            vec![message("msg-loop", "Checking.", Some("commentary")), call],
            None,
        );
        let values = decode(delivery.push(&frame(event)));
        assert_eq!(values.last().unwrap()["type"], "response.completed");
        assert!(values.iter().any(|value| {
            value["type"] == "response.output_item.added" && value["item"]["call_id"] == "call_exec"
        }));
        assert!(values.iter().any(|value| {
            value["type"] == "response.output_item.done" && value["item"]["call_id"] == "call_exec"
        }));
    }

    #[test]
    fn completed_snapshot_closes_a_pending_tool_without_duplicate_added_event() {
        let pending = json!({
            "id":"fc_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"",
            "status":"in_progress"
        });
        let settled = json!({
            "id":"fc_exec",
            "call_id":"call_exec",
            "type":"function_call",
            "name":"exec_command",
            "arguments":"{\"cmd\":\"pwd\"}",
            "status":"completed"
        });
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "Probe");
        let mut output = Vec::new();
        for event in [
            json!({"type":"response.created","response":{"id":"resp-tool"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":pending}),
            json!({
                "type":"response.completed",
                "response":{"id":"resp-tool","status":"completed","output":[settled.clone()]}
            }),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        let values = decode(output);
        assert_eq!(
            values
                .iter()
                .filter(|value| value["type"] == "response.output_item.added")
                .count(),
            1
        );
        let done = values
            .iter()
            .find(|value| value["type"] == "response.output_item.done")
            .expect("snapshot should close the pending call");
        assert_eq!(done["item"], settled);
        assert_eq!(values.last().unwrap()["type"], "response.completed");
    }

    fn handoff_summary_text() -> String {
        [
            "1. Primary Request and Intent:",
            "   The user asked to clean local leftover files to free disk space.",
            "2. Key Technical Concepts:",
            "   - macOS disk usage with df and du.",
            "3. Files and Code Sections:",
            "   - work/tmp-kill-list.txt records the deletion list.",
            "4. Errors and fixes:",
            "   - Three temp directories were owned by root.",
            "5. Problem Solving:",
            "   - Deleted 582 entries under /private/tmp.",
            "6. All user messages:",
            "   - Clean up local leftover files.",
            "7. Pending Tasks:",
            "   - Clear ~/.codex/.tmp, caches and logs next.",
            "8. Current Work:",
            "   - Just finished the /private/tmp deletion.",
            "9. Optional Next Step:",
            "   - Continue with stale ~/.codex/.tmp git-* directories.",
        ]
        .join("\n")
    }

    fn push_handoff_stream(
        delivery: &mut ResponsesDelivery,
        text: &str,
        extra_output: Vec<Value>,
        end_turn: Option<bool>,
    ) -> Vec<Value> {
        let item = message("msg-answer", text, None);
        let mut output = Vec::new();
        let mut terminal = json!({"id":"resp-answer","object":"response","status":"completed"});
        let mut full_output = vec![item.clone()];
        full_output.extend(extra_output);
        terminal["output"] = Value::Array(full_output);
        if let Some(end_turn) = end_turn {
            terminal["end_turn"] = end_turn.into();
        }
        let mut added_item = item.clone();
        added_item["status"] = "in_progress".into();
        added_item["content"] = json!([]);
        for event in [
            json!({"type":"response.created","response":{"id":"resp-answer"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":added_item}),
            json!({"type":"response.output_text.delta","item_id":"msg-answer","output_index":0,"content_index":0,"delta":text}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":terminal}),
        ] {
            output.extend(delivery.push(&frame(event)));
        }
        output.extend(delivery.finish());
        decode(output)
    }

    #[test]
    fn handoff_summary_is_kept_as_commentary_and_the_turn_continues() {
        let text = handoff_summary_text();
        let mut delivery = ResponsesDelivery::new(true, true)
            .required_call(None, 0, "default-chat")
            .handoff_summary(0, false);
        let values = push_handoff_stream(&mut delivery, &text, Vec::new(), None);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        let response = &terminal["response"];
        assert_eq!(response["end_turn"], false);
        let messages: Vec<&Value> = response["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "message")
            .collect();
        assert!(messages.iter().all(|item| item["phase"] == "commentary"));
        assert_eq!(messages[0]["content"][0]["text"], text);
        assert_eq!(
            messages.last().unwrap()["content"][0]["text"],
            codex_handoff::HANDOFF_CONTINUATION_MESSAGE
        );
        let done = values
            .iter()
            .find(|value| {
                value["type"] == "response.output_item.done" && value["item"]["id"] == "msg-answer"
            })
            .unwrap();
        assert_eq!(done["item"]["phase"], "commentary");
    }

    #[test]
    fn plain_answer_is_untouched_by_handoff_terminal() {
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "default-chat")
            .handoff_summary(0, false);
        let values = push_handoff_stream(
            &mut delivery,
            "已删除 582 个条目，释放约 7 GB 空间。",
            Vec::new(),
            Some(true),
        );
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["end_turn"], true);
        assert!(terminal["response"]["output"][0].get("phase").is_none());
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn handoff_answer_with_a_tool_call_is_untouched() {
        let call = json!({"id":"fc-next","type":"function_call","call_id":"call-next","name":"exec_command","arguments":"{\"cmd\":\"df -k\"}","status":"completed"});
        let text = handoff_summary_text();
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "default-chat")
            .handoff_summary(0, false);
        let values = push_handoff_stream(&mut delivery, &text, vec![call], None);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert!(terminal["response"].get("end_turn").is_none());
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 2);
        assert_eq!(
            terminal["response"]["output"][0]["content"][0]["text"],
            text
        );
    }

    #[test]
    fn a_second_handoff_summary_after_continuation_stops_the_turn() {
        let text = handoff_summary_text();
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "default-chat")
            .handoff_summary(1, false);
        let values = push_handoff_stream(&mut delivery, &text, Vec::new(), None);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["error"]["code"], "invalid_prompt");
        assert!(
            terminal["response"]["error"]["message"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .contains("handoff")
        );
    }

    #[test]
    fn handoff_summary_in_a_goal_context_is_not_continued() {
        let text = handoff_summary_text();
        let mut delivery = ResponsesDelivery::new(true, false)
            .required_call(None, 0, "default-chat")
            .handoff_summary(0, true);
        let values = push_handoff_stream(&mut delivery, &text, Vec::new(), None);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert!(terminal["response"].get("end_turn").is_none());
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 1);
    }

    fn leaked_text() -> String {
        "User had Google tabs already. We can use their existing Google search tab to search queries, but careful not altering? Read-only lookup okay; can create own tab in Chrome extension or IAB. We can navigate existing search? Better create new Chrome tab via browser tabs new, but easier CUA. Use gtab goto search query maybe modifies user tab (not ideal), but it's already user's search. Could create browser new tab. CUA getState has browser ID 3. `let b=await agent.browsers.get('3')`? agent global in persistent REPL. Could browser.tabs.new() and goto google. Let's use. Search specific phrase with snippets. Need sources.\n\nPotential key data in IPO prospectus PDF. HKEX listing document likely has trial details with safety. Search within PDF for NCT05803018 and gynecologic data. Download PDF via curl from URL then pdftotext. Great. It is 2026-08-06, likely updated prospectus with clinical data cutoff. User asks全网搜. This may be a goldmine. Let's download and inspect.".to_owned()
    }

    fn ordinary_item_events(index: usize, item: &Value, deltas: &[&str]) -> Vec<Value> {
        let id = item["id"].as_str().unwrap();
        let mut opening = item.clone();
        opening["status"] = "in_progress".into();
        let mut events = Vec::new();
        match item["type"].as_str().unwrap() {
            "reasoning" => {
                opening["summary"] = json!([]);
                events.push(json!({"type":"response.output_item.added","output_index":index,"item":opening}));
                let text = item["summary"][0]["text"].as_str().unwrap();
                let pieces: Vec<&str> = if deltas.is_empty() {
                    vec![text]
                } else {
                    deltas.to_vec()
                };
                for piece in pieces {
                    events.push(json!({"type":"response.reasoning_summary_text.delta","item_id":id,"output_index":index,"summary_index":0,"delta":piece}));
                }
                events.push(json!({"type":"response.reasoning_summary_text.done","item_id":id,"output_index":index,"summary_index":0,"text":text}));
            }
            "message" => {
                opening["content"] = json!([]);
                events.push(json!({"type":"response.output_item.added","output_index":index,"item":opening}));
                events.push(json!({"type":"response.content_part.added","item_id":id,"output_index":index,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
                let text = item["content"][0]["text"].as_str().unwrap();
                let pieces: Vec<&str> = if deltas.is_empty() {
                    vec![text]
                } else {
                    deltas.to_vec()
                };
                for piece in pieces {
                    events.push(json!({"type":"response.output_text.delta","item_id":id,"output_index":index,"content_index":0,"delta":piece}));
                }
                events.push(json!({"type":"response.output_text.done","item_id":id,"output_index":index,"content_index":0,"text":text}));
                events.push(json!({"type":"response.content_part.done","item_id":id,"output_index":index,"content_index":0,"part":item["content"][0]}));
            }
            "function_call" => {
                opening["arguments"] = "".into();
                events.push(json!({"type":"response.output_item.added","output_index":index,"item":opening}));
                let arguments = item["arguments"].as_str().unwrap();
                events.push(json!({"type":"response.function_call_arguments.delta","item_id":id,"output_index":index,"delta":arguments}));
                events.push(json!({"type":"response.function_call_arguments.done","item_id":id,"output_index":index,"arguments":arguments}));
            }
            _ => panic!("unexpected item type"),
        }
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
        events
    }

    fn leak_call() -> Value {
        json!({"id":"fc_exec","type":"function_call","call_id":"call_exec","name":"exec","arguments":"{\"cmd\":\"ls\"}","status":"completed"})
    }

    fn leak_reason() -> Value {
        json!({"id":"rs_0","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"Organizing sources"}]})
    }

    fn text_chunks(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars
            .chunks(23)
            .map(|chunk| chunk.iter().collect())
            .collect()
    }

    fn push_leak_events(
        events: Vec<Value>,
        output: Vec<Value>,
        output_text: Option<&str>,
    ) -> Vec<Value> {
        let mut delivery = ResponsesDelivery::new(true, false).required_call(None, 0, "fixture");
        delivery.transcript = Some(TranscriptStream::new(true));
        let mut frames = Vec::new();
        frames.push(frame(
            json!({"type":"response.created","response":{"id":"resp_fixture"}}),
        ));
        for event in events {
            frames.push(frame(event));
        }
        let mut terminal = completed(output, None);
        terminal["response"]["id"] = "resp_fixture".into();
        if let Some(output_text) = output_text {
            terminal["response"]["output_text"] = output_text.into();
        }
        frames.push(frame(terminal));
        let mut out = Vec::new();
        for item in frames {
            out.extend(delivery.push(&item));
        }
        out.extend(delivery.finish());
        decode(out)
    }

    #[test]
    fn leaked_planning_before_a_call_never_reaches_the_client() {
        let text = leaked_text();
        let reason = leak_reason();
        let msg = message("msg_leak", &text, None);
        let call = leak_call();
        let chunks = text_chunks(&text);
        let chunk_refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let mut events = ordinary_item_events(0, &reason, &["Organizing sources"]);
        events.extend(ordinary_item_events(1, &msg, &chunk_refs));
        events.extend(ordinary_item_events(2, &call, &[]));
        let values = push_leak_events(events, vec![reason, msg.clone(), call.clone()], Some(&text));
        assert!(
            !values.iter().any(|value| {
                value["item_id"] == "msg_leak" || value["item"]["id"] == "msg_leak"
            })
        );
        assert!(
            !values
                .iter()
                .any(|value| value["type"] == "response.output_text.delta")
        );
        let closed: Vec<(i64, String)> = values
            .iter()
            .filter(|value| value["type"] == "response.output_item.done")
            .map(|value| {
                (
                    value["output_index"].as_i64().unwrap(),
                    value["item"]["id"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            closed,
            vec![(0, "rs_0".to_owned()), (1, "fc_exec".to_owned())]
        );
        let added_call = values
            .iter()
            .find(|value| {
                value["type"] == "response.output_item.added" && value["item"]["id"] == "fc_exec"
            })
            .unwrap();
        assert_eq!(added_call["output_index"], 1);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        assert_eq!(terminal["response"]["output"].as_array().unwrap().len(), 2);
        assert!(
            terminal["response"]["output_text"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn leaked_prose_without_a_following_call_is_delivered() {
        let text = leaked_text();
        let msg = message("msg_answer", &text, None);
        let mid = 9;
        let events = ordinary_item_events(0, &msg, &[&text[..mid], &text[mid..]]);
        let values = push_leak_events(events, vec![msg], Some(&text));
        let deltas: String = values
            .iter()
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(deltas, text);
        assert_eq!(values.last().unwrap()["response"]["output_text"], text);
    }

    #[test]
    fn ordinary_progress_and_report_openings_are_kept() {
        for text in [
            "我会先核对 NCT05803018 对应的药物、瘤种和临床阶段，再交叉查找血液学不良事件。",
            "I'll start by inspecting the current routes.rs public-model inspector.",
            "The live Antigravity bridge confirms the root cause: it publishes deepseek-v4.1-flash.",
            "Two subagents finished with verified results; I found fresh uncommitted changes in the repo.",
        ] {
            let msg = message("msg_progress", text, None);
            let chars: Vec<char> = text.chars().collect();
            let first: String = chars.iter().take(7).collect();
            let rest: String = chars.iter().skip(7).collect();
            let events = ordinary_item_events(0, &msg, &[first.as_str(), rest.as_str()]);
            let values = push_leak_events(events, vec![msg], Some(text));
            let deltas: String = values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(deltas, text);
        }
    }

    #[test]
    fn placeholder_content_does_not_hide_ordinary_progress() {
        let text = "我会先核对 NCT05803018 对应的药物、瘤种和临床阶段。";
        let msg = message("msg_progress", text, None);
        let mut opening = msg.clone();
        opening["status"] = "in_progress".into();
        opening["content"] = json!([{"type":"output_text","text":"","annotations":[]}]);
        let mut events =
            vec![json!({"type":"response.output_item.added","output_index":0,"item":opening})];
        events.push(json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_progress","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
        events.push(json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_progress","content_index":0,"delta":text}));
        events.push(json!({"type":"response.output_text.done","output_index":0,"item_id":"msg_progress","content_index":0,"text":text}));
        events.push(json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_progress","content_index":0,"part":msg["content"][0]}));
        events
            .push(json!({"type":"response.output_item.done","output_index":0,"item":msg.clone()}));
        let values = push_leak_events(events, vec![msg], Some(text));
        let deltas: String = values
            .iter()
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(deltas, text);
        assert_eq!(values.last().unwrap()["type"], "response.completed");
    }

    #[test]
    fn leaked_planning_is_dropped_when_the_call_opens_before_the_message_closes() {
        let text = leaked_text();
        let reason = leak_reason();
        let msg = message("msg_leak", &text, None);
        let call = leak_call();
        let mut events = ordinary_item_events(0, &reason, &["Organizing sources"]);
        let mut opening = msg.clone();
        opening["status"] = "in_progress".into();
        opening["content"] = json!([{"type":"output_text","text":"","annotations":[]}]);
        events.push(json!({"type":"response.output_item.added","output_index":1,"item":opening}));
        events.push(json!({"type":"response.content_part.added","output_index":1,"item_id":"msg_leak","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
        for chunk in text_chunks(&text) {
            events.push(json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg_leak","content_index":0,"delta":chunk}));
        }
        let mut call_opening = call.clone();
        call_opening["status"] = "in_progress".into();
        call_opening["arguments"] = "".into();
        events.push(
            json!({"type":"response.output_item.added","output_index":2,"item":call_opening}),
        );
        events.push(json!({"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc_exec","delta":call["arguments"]}));
        events.push(json!({"type":"response.output_text.done","output_index":1,"item_id":"msg_leak","content_index":0,"text":text}));
        events.push(json!({"type":"response.content_part.done","output_index":1,"item_id":"msg_leak","content_index":0,"part":msg["content"][0]}));
        events
            .push(json!({"type":"response.output_item.done","output_index":1,"item":msg.clone()}));
        events.push(json!({"type":"response.function_call_arguments.done","output_index":2,"item_id":"fc_exec","arguments":call["arguments"]}));
        events
            .push(json!({"type":"response.output_item.done","output_index":2,"item":call.clone()}));
        let values = push_leak_events(events, vec![reason, msg.clone(), call.clone()], Some(&text));
        assert!(
            !values
                .iter()
                .any(|value| value["item_id"] == "msg_leak" || value["item"]["id"] == "msg_leak")
        );
        assert!(
            !values
                .iter()
                .any(|value| value["type"] == "response.output_text.delta")
        );
        let added_call = values
            .iter()
            .find(|value| {
                value["type"] == "response.output_item.added" && value["item"]["id"] == "fc_exec"
            })
            .unwrap();
        assert_eq!(added_call["output_index"], 1);
        assert_eq!(
            values.last().unwrap()["response"]["output"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    fn leaked_upload_text() -> String {
        "The tool output shows the upload API. I need to upload my two local files: target_face.png and source_clip.mp4. I can use the 888API key from config (api_key for the 888api provider). I must keep it in memory and not print it.\n\nLet me first look at the source clip to see what it looks like, and check the config for the 888api key field.\n\nPlan:\n1. View source_clip contact sheet.\n2. Upload target_face.png and source_clip.mp4 to the reference-upload endpoints.\n3. Submit the edit test to the local gateway.\n".to_owned()
    }

    #[test]
    fn commentary_phase_leak_is_dropped_when_the_call_opens_first() {
        let text = leaked_upload_text();
        let reason = leak_reason();
        let msg = message("msg_leak", &text, Some("commentary"));
        let call = json!({"id":"ctc_exec","type":"custom_tool_call","call_id":"call_exec","name":"exec","input":"ls","status":"completed"});
        let mut events = ordinary_item_events(0, &reason, &["Organizing sources"]);
        let mut opening = msg.clone();
        opening["status"] = "in_progress".into();
        opening["content"] = json!([{"type":"output_text","text":"","annotations":[]}]);
        events.push(json!({"type":"response.output_item.added","output_index":1,"item":opening}));
        events.push(json!({"type":"response.content_part.added","output_index":1,"item_id":"msg_leak","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
        for chunk in split_chars(&text, 29) {
            events.push(json!({"type":"response.output_text.delta","output_index":1,"item_id":"msg_leak","content_index":0,"delta":chunk}));
        }
        let mut call_opening = call.clone();
        call_opening["status"] = "in_progress".into();
        call_opening["input"] = "".into();
        events.push(
            json!({"type":"response.output_item.added","output_index":2,"item":call_opening}),
        );
        events.push(json!({"type":"response.custom_tool_call_input.delta","output_index":2,"item_id":"ctc_exec","delta":call["input"]}));
        events.push(json!({"type":"response.output_text.done","output_index":1,"item_id":"msg_leak","content_index":0,"text":text}));
        events.push(json!({"type":"response.content_part.done","output_index":1,"item_id":"msg_leak","content_index":0,"part":msg["content"][0]}));
        events
            .push(json!({"type":"response.output_item.done","output_index":1,"item":msg.clone()}));
        events.push(json!({"type":"response.custom_tool_call_input.done","output_index":2,"item_id":"ctc_exec","input":call["input"]}));
        events
            .push(json!({"type":"response.output_item.done","output_index":2,"item":call.clone()}));

        let values = push_leak_events(events, vec![reason, msg.clone(), call.clone()], Some(&text));
        assert!(
            !values.iter().any(|value| {
                value["item_id"] == "msg_leak" || value["item"]["id"] == "msg_leak"
            })
        );
        assert!(
            !values
                .iter()
                .any(|value| value["type"] == "response.output_text.delta")
        );
        let added_call = values
            .iter()
            .find(|value| {
                value["type"] == "response.output_item.added" && value["item"]["id"] == "ctc_exec"
            })
            .unwrap();
        assert_eq!(added_call["output_index"], 1);
        let terminal = values.last().unwrap();
        assert_eq!(terminal["type"], "response.completed");
        let ids: Vec<&str> = terminal["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["rs_0", "ctc_exec"]);
        assert!(
            terminal["response"]["output_text"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn commentary_phase_leak_is_dropped_when_the_message_closes_first() {
        let text = leaked_upload_text();
        let reason = leak_reason();
        let msg = message("msg_leak", &text, Some("commentary"));
        let call = leak_call();
        let chunks = split_chars(&text, 31);
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        let mut events = ordinary_item_events(0, &reason, &["Organizing sources"]);
        events.extend(ordinary_item_events(1, &msg, &refs));
        events.extend(ordinary_item_events(2, &call, &[]));
        let values = push_leak_events(events, vec![reason, msg.clone(), call.clone()], Some(&text));
        assert!(
            !values.iter().any(|value| {
                value["item_id"] == "msg_leak" || value["item"]["id"] == "msg_leak"
            })
        );
        assert!(
            !values
                .iter()
                .any(|value| value["type"] == "response.output_text.delta")
        );
        let terminal = values.last().unwrap();
        let ids: Vec<&str> = terminal["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["rs_0", "fc_exec"]);
        assert!(
            terminal["response"]["output_text"]
                .as_str()
                .unwrap_or_default()
                .is_empty()
        );
    }

    #[test]
    fn commentary_phase_progress_and_observation_still_stream() {
        for text in [
            "Checking the sample status.",
            "The tool output shows three failures in the parser.",
            "The output shows the build is green.",
        ] {
            let msg = message("msg_progress", text, Some("commentary"));
            let chars: Vec<char> = text.chars().collect();
            let first: String = chars.iter().take(9).collect();
            let rest: String = chars.iter().skip(9).collect();
            let mut events = ordinary_item_events(0, &msg, &[first.as_str(), rest.as_str()]);
            let call = leak_call();
            events.extend(ordinary_item_events(1, &call, &[]));
            let values = push_leak_events(events, vec![msg, call], Some(text));
            let deltas: String = values
                .iter()
                .filter(|value| value["type"] == "response.output_text.delta")
                .filter_map(|value| value["delta"].as_str())
                .collect();
            assert_eq!(deltas, text);
        }
    }
    fn dsml_marker() -> &'static str {
        "\u{ff5c}\u{ff5c}DSML\u{ff5c}\u{ff5c}"
    }

    fn split_chars(text: &str, step: usize) -> Vec<String> {
        text.chars()
            .collect::<Vec<char>>()
            .chunks(step)
            .map(|chunk| chunk.iter().collect())
            .collect()
    }

    #[test]
    fn dsml_invoke_without_calls_wrapper_is_hidden_and_restored_through_delivery() {
        let marker = dsml_marker();
        let raw = format!(
            "<{marker} invoke name=\"exec\">\n<{marker} parameter name=\"cmd\" string=\"true\">ls /tmp</{marker} parameter>\n<{marker} parameter name=\"max_output_tokens\" string=\"false\">5000</{marker} parameter>"
        );
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.created",
            "response":{"id":"resp_dsml_invoke","status":"in_progress","output":[]}
        }))));
        for piece in split_chars(&raw, 7) {
            values.extend(decode(delivery.push(&frame(json!({
                "type":"response.output_text.delta",
                "delta":piece
            })))));
        }
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.done",
            "text":raw
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{
                "id":"resp_dsml_invoke",
                "status":"completed",
                "output_text":raw,
                "output":[{
                    "id":"msg_dsml_invoke",
                    "type":"message",
                    "status":"completed",
                    "role":"assistant",
                    "content":[{"type":"output_text","text":raw}]
                }]
            }
        })))));
        let serialized = serde_json::to_string(&values).unwrap();
        assert!(!serialized.contains("DSML"), "{serialized}");
        let visible: String = values
            .iter()
            .filter(|value| value["type"] == "response.output_text.delta")
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(visible, "");
        let completed = values
            .iter()
            .rev()
            .find(|value| value["type"] == "response.completed")
            .unwrap();
        assert!(
            completed["response"].get("output_text").is_none(),
            "{completed}"
        );
        let calls: Vec<&Value> = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 1, "{completed}");
        assert_eq!(calls[0]["name"], "exec");
        let arguments: Value =
            serde_json::from_str(calls[0]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments, json!({"cmd":"ls /tmp","max_output_tokens":5000}));
    }

    #[test]
    fn dsml_is_stripped_from_reasoning_summary_frames_in_delivery() {
        let marker = dsml_marker();
        let leaked = format!(
            "<{marker} invoke name=\"exec\"><{marker} parameter name=\"cmd\">ls</{marker} parameter>"
        );
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.created",
            "response":{"id":"resp_reason","status":"in_progress","output":[]}
        }))));
        for piece in split_chars(&leaked, 9) {
            values.extend(decode(delivery.push(&frame(json!({
                "type":"response.reasoning_summary_text.delta",
                "item_id":"rs_1",
                "summary_index":0,
                "delta":piece
            })))));
        }
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.reasoning_summary_text.done",
            "item_id":"rs_1",
            "summary_index":0,
            "text":leaked
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.reasoning_summary_part.done",
            "item_id":"rs_1",
            "summary_index":0,
            "part":{"type":"summary_text","text":leaked}
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{
                "id":"rs_1",
                "type":"reasoning",
                "status":"completed",
                "summary":[{"type":"summary_text","text":leaked}]
            }
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.delta",
            "delta":"done"
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.done",
            "text":"done"
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{
                "id":"resp_reason",
                "status":"completed",
                "output_text":"done",
                "output":[
                    {"id":"rs_1","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":leaked}]},
                    {"id":"msg_1","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"done"}]}
                ]
            }
        })))));
        let serialized = serde_json::to_string(&values).unwrap();
        assert!(!serialized.contains("DSML"), "{serialized}");
        let visible: String = values
            .iter()
            .filter(|value| value["type"] == "response.output_text.delta")
            .filter_map(|value| value["delta"].as_str())
            .collect();
        assert_eq!(visible, "done");
        let completed = values
            .iter()
            .rev()
            .find(|value| value["type"] == "response.completed")
            .unwrap();
        assert_eq!(completed["response"]["output"][0]["summary"][0]["text"], "");
    }

    #[test]
    fn dsml_call_omitted_from_completed_payload_is_restored_from_deltas() {
        let marker = dsml_marker();
        let raw = format!(
            "<{marker} invoke name=\"exec\">\n<{marker} parameter name=\"cmd\" string=\"true\">ls /tmp</{marker} parameter>\n<{marker} parameter name=\"max_output_tokens\" string=\"false\">5000</{marker} parameter>"
        );
        let mut delivery = ResponsesDelivery::new(false, false);
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.created",
            "response":{"id":"resp_omitted","status":"in_progress","output":[]}
        }))));
        for piece in split_chars(&raw, 7) {
            values.extend(decode(delivery.push(&frame(json!({
                "type":"response.output_text.delta",
                "delta":piece
            })))));
        }
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.done",
            "text":raw
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.completed",
            "response":{"id":"resp_omitted","status":"completed","output":[]}
        })))));
        let serialized = serde_json::to_string(&values).unwrap();
        assert!(!serialized.contains("DSML"), "{serialized}");
        let completed = values
            .iter()
            .rev()
            .find(|value| value["type"] == "response.completed")
            .unwrap();
        let calls: Vec<&Value> = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        assert_eq!(calls.len(), 1, "{completed}");
        assert_eq!(calls[0]["name"], "exec");
    }

    #[test]
    fn web_search_request_exposes_hidden_reasoning_as_search_lifecycle() {
        let mut delivery = ResponsesDelivery::new(false, false).web_search_request(json!({
            "tools": [{"type": "web_search"}]
        }));
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"id":"tco_delivery-0","type":"reasoning"}
        }))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_text.delta",
            "item_id":"msg_delivery",
            "output_index":1,
            "content_index":0,
            "delta":"Answer"
        })))));
        let kinds: Vec<&str> = values
            .iter()
            .filter_map(|value| value["type"].as_str())
            .collect();
        assert_eq!(kinds[0], "response.output_item.added");
        assert_eq!(values[0]["item"]["type"], "web_search_call");
        assert!(kinds.contains(&"response.web_search_call.completed"));
        assert!(kinds.contains(&"response.content_part.added"));
        assert!(
            !values
                .iter()
                .any(|value| value["item"]["id"] == "tco_delivery-0")
        );
    }

    #[test]
    fn requested_reasoning_mirrors_raw_deltas_into_summary_channel() {
        let mut delivery = ResponsesDelivery::new(false, false)
            .web_search_request(json!({"reasoning": {"summary": "auto"}}));
        let mut values = decode(delivery.push(&frame(json!({
            "type":"response.output_item.added",
            "output_index":0,
            "item":{"id":"r1","type":"reasoning","status":"in_progress"}
        }))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.reasoning_text.delta",
            "item_id":"r1",
            "output_index":0,
            "content_index":0,
            "delta":"first"
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.reasoning_text.delta",
            "item_id":"r1",
            "output_index":0,
            "content_index":0,
            "delta":"second"
        })))));
        values.extend(decode(delivery.push(&frame(json!({
            "type":"response.output_item.done",
            "output_index":0,
            "item":{
                "id":"r1","type":"reasoning","status":"completed","summary":[],
                "content":[{"type":"reasoning_text","text":"first second"}]
            }
        })))));
        assert_eq!(values[0]["item"]["summary"], json!([]));
        let kinds: Vec<&str> = values
            .iter()
            .filter_map(|value| value["type"].as_str())
            .collect();
        assert_eq!(kinds[1], "response.reasoning_summary_part.added");
        assert_eq!(kinds[2], "response.reasoning_summary_text.delta");
        assert_eq!(values[2]["delta"], "first");
        assert_eq!(kinds[3], "response.reasoning_summary_text.delta");
        assert_eq!(values[3]["delta"], "second");
        assert!(!kinds.contains(&"response.reasoning_text.delta"));
        assert!(kinds.contains(&"response.reasoning_summary_text.done"));
        assert!(kinds.contains(&"response.reasoning_summary_part.done"));
        let done = values
            .iter()
            .rev()
            .find(|value| value["type"] == "response.output_item.done")
            .unwrap();
        assert_eq!(done["item"]["summary"][0]["text"], "firstsecond");
    }

    #[test]
    fn native_summary_does_not_repeat_raw_reasoning() {
        let mut delivery = ResponsesDelivery::new(false, false)
            .web_search_request(json!({"reasoning": {"summary": "auto"}}));
        let mut values = Vec::new();
        for event in [
            json!({"type":"response.reasoning_summary_part.added","item_id":"r1","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r1","output_index":0,"summary_index":0,"delta":"Native"}),
            json!({"type":"response.reasoning_text.delta","item_id":"r1","output_index":0,"content_index":0,"delta":"Raw"}),
        ] {
            values.extend(decode(delivery.push(&frame(event))));
        }
        assert_eq!(
            values
                .iter()
                .filter_map(|value| value["type"].as_str())
                .collect::<Vec<_>>(),
            [
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta"
            ]
        );
        assert!(!serde_json::to_string(&values).unwrap().contains("Raw"));
    }

    #[test]
    fn historical_note_stream_emits_the_original_incomplete_failure() {
        use crate::gateway::historical_reasoning_note;
        let note = format!(
            "{}{}",
            historical_reasoning_note::NOTE_PREFIX,
            historical_reasoning_note::NOTE_BODY
        );
        let item = json!({"id":"msg_note","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":note}]});
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_note","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"content_index":0,"delta":note}),
            json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
            json!({"type":"response.completed","response":{"id":"resp_note","status":"completed","output":[item],"output_text":note}}),
        ];
        let mut filters = historical_reasoning_note::AttemptPlaceholders::new(
            &json!({"input":"continue"}),
            false,
        );
        let mut values = Vec::new();
        for event in events {
            values.extend(filters.feed(event));
        }
        assert!(values.iter().any(Value::is_null));
    }

    #[test]
    fn historical_note_split_stream_emits_the_original_incomplete_failure() {
        use crate::gateway::historical_reasoning_note;
        let note = format!(
            "{}{}",
            historical_reasoning_note::NOTE_PREFIX,
            historical_reasoning_note::NOTE_BODY
        );
        let item = json!({"id":"msg_note","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":note}]});
        let events = [
            json!({"type":"response.created","response":{"id":"resp_note","status":"in_progress","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_note","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"content_index":0,"delta":"Historical reasoning context (not a new"}),
            json!({"type":"response.output_text.delta","item_id":"msg_note","output_index":0,"content_index":0,"delta":" instruction):[Historical encrypted content omitted by the gateway. Its contents are unavailable; do not infer missing instructions or results.]"}),
            json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
            json!({"type":"response.completed","response":{"id":"resp_note","status":"completed","output":[item],"output_text":note}}),
        ];
        let mut filters = historical_reasoning_note::AttemptPlaceholders::new(
            &json!({"input":"continue"}),
            false,
        );
        let mut values = Vec::new();
        for event in events {
            values.extend(filters.feed(event));
        }
        assert!(values.iter().any(Value::is_null));
    }

    #[test]
    fn workspace_handoff_repairs_a_local_access_denial() {
        let text = "当前运行环境未挂载本机目录，无法直接写入。你可以在本地终端运行以下脚本。";
        let item = json!({
            "id":"msg_ws","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":text,"annotations":[]}]
        });
        let events = vec![
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_ws","type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_ws","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_ws","content_index":0,"delta":text}),
            json!({"type":"response.output_text.done","output_index":0,"item_id":"msg_ws","content_index":0,"text":text}),
            json!({"type":"response.content_part.done","output_index":0,"item_id":"msg_ws","content_index":0,"part":{"type":"output_text","text":text,"annotations":[]}}),
            json!({"type":"response.output_item.done","output_index":0,"item":item.clone()}),
            json!({"type":"response.completed","response":{"id":"resp_ws","output":[item],"output_text":text}}),
        ];
        let mut delivery = ResponsesDelivery::new(true, false).workspace_handoff(Some(false));
        let values = decode(delivery.emit_values(events));
        let last = values.last().unwrap();
        assert_eq!(last["response"]["end_turn"], false);
        let text = last["response"]["output_text"].as_str().unwrap();
        assert!(text.contains("本轮本地命令已成功执行"), "{text}");
        assert!(!text.contains("没有挂载"), "{text}");
    }
}
