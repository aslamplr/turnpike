//! Streaming bridge: OpenAI chat-completions SSE chunks → Anthropic SSE
//! events. Stateful, mirroring Ollama's `StreamConverter`: block indexing,
//! thinking→text→tool_use transitions (a late reasoning span opens a fresh
//! thinking block; text after a tool call closes the tool block first),
//! `input_json_delta` accumulation, and final usage/stop-reason reporting.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::{earliest_stop, format_sse, synthetic_signature, ResponseOptions};

/// One converted SSE event ready to be framed and flushed.
pub struct Event {
    pub name: String,
    pub data: Value,
}

/// An upstream error carried inside a data chunk: `{"error": "…"}` bare, or
/// OpenAI-style `{"error": {"message": …, "type": …}}`. Returns the message
/// and, when the upstream named its own error type, that too. `None` for a
/// happy-path or usage-only chunk.
fn in_band_error(chunk: &Value) -> Option<(Option<String>, String)> {
    let e = chunk.get("error").filter(|e| !e.is_null())?;
    let msg = e
        .as_str()
        .map(String::from)
        .or_else(|| e.get("message").and_then(Value::as_str).map(String::from))?;
    if msg.is_empty() {
        return None;
    }
    let etype = e.get("type").and_then(Value::as_str).map(String::from);
    Some((etype, msg))
}

enum OpenBlock {
    Thinking(usize),
    Text(usize),
    Tool(usize),
}

struct ToolState {
    anthropic_index: usize,
    /// The upstream's own tool_call id, captured at `content_block_start` —
    /// the key an Auto mode review's verdicts must match.
    id: String,
    /// The tool name, and whether the *gateway* executes it
    /// (`server_tool_use`): a gateway-executed search is not a client action
    /// and is never classified.
    name: String,
    server: bool,
    /// The accumulated `partial_json` fragments, so a reviewed call can be
    /// presented as the complete JSON the client received.
    args: String,
}

pub struct StreamConverter {
    id: String,
    model: String,
    input_estimate: u64,

    started: bool,
    block_index: usize,
    open_block: Option<OpenBlock>,
    tools: std::collections::HashMap<u64, ToolState>,
    finished: bool,
    /// A terminal error event has been emitted. Nothing — not
    /// `finish`/`finish_message`, not another block — may follow it.
    errored: bool,
    /// Real usage from the provider, captured from usage-bearing chunks
    /// (stream_options.include_usage sends it in a final choices-less chunk).
    usage: Option<Value>,

    /// Emit thinking blocks only when the request asked for them. The upstream
    /// returns `reasoning_content` on essentially every call, so an ungated
    /// converter surfaces thinking to clients that never asked — including one
    /// that sent `thinking: {type: "disabled"}`.
    thinking_requested: bool,
    /// The request's `stop_sequences`. Deliberately not forwarded upstream:
    /// OpenAI strips the sequence from the text it returns, so a hit can only
    /// be recovered by detecting it here.
    stop_sequences: Vec<String>,
    /// `max(len(stop_sequences)) - 1`. A sequence can straddle two deltas, so
    /// that many characters are held back rather than emitted.
    hold_back: usize,
    /// Text received but not yet safe to emit.
    pending_text: String,
    /// The open thinking block's text so far, for its synthetic signature.
    thinking_text: String,
    /// The stop sequence that fired, if any. Its presence also means the
    /// caller must stop reading the upstream — the sequence was never
    /// forwarded, so the model is still generating.
    stop_override: Option<String>,

    /// Tool names the *gateway* executes (the search middleware). A call to
    /// one of these opens Anthropic's `server_tool_use` block rather than
    /// `tool_use`, because the client must not be asked to run it.
    server_tools: Vec<String>,
    /// When true, an iteration's `finish_reason` closes its blocks but leaves
    /// the message open: the middleware loop may follow it with another
    /// iteration on the same stream. See `end_iteration`/`finish_message`.
    defer_finish: bool,
    /// When true, each streamed tool call's id, name, and argument fragments
    /// are retained in `ToolState` so [`emitted_tool_uses`] can report the
    /// complete call. Off by default — only the Auto mode reviewer reads it.
    capture_tool_uses: bool,
    /// The iteration that just finished, held for `end_iteration`.
    iteration_stop: Option<String>,
    iteration_usage: Option<Value>,
    /// `safeguard_results` to stamp into the terminating `message_delta`'s
    /// delta. Set just before `finish`/`finish_message` when the Auto mode
    /// review ran. `None` = the field is omitted — correct only when the
    /// request never asked for a review; once the gateway's reviewer is on,
    /// the field is always stamped, because an omission (not a failure) is
    /// what permanently flips the session to the client's local fallback.
    safeguard_results: Option<Value>,
}

/// The Anthropic-shaped usage object for an OpenAI usage value — the one
/// conversion the finish branch, the deferred-finish usage refinement, and
/// `finish`'s callers share.
fn anthropic_usage(usage: &Value) -> Value {
    let (input, cached, output) = super::split_usage(usage);
    let mut out = json!({"input_tokens": input, "output_tokens": output});
    if let Some(c) = cached {
        out["cache_read_input_tokens"] = json!(c);
    }
    out
}

impl StreamConverter {
    pub fn new(id: String, model: String, input_estimate: u64) -> Self {
        Self {
            id,
            model,
            input_estimate,
            started: false,
            block_index: 0,
            open_block: None,
            tools: HashMap::new(),
            finished: false,
            errored: false,
            usage: None,
            thinking_requested: false,
            stop_sequences: Vec::new(),
            hold_back: 0,
            pending_text: String::new(),
            thinking_text: String::new(),
            stop_override: None,
            server_tools: Vec::new(),
            defer_finish: false,
            capture_tool_uses: false,
            iteration_stop: None,
            iteration_usage: None,
            safeguard_results: None,
        }
    }

    /// Apply the request's intent to how the response is shaped.
    pub fn with_options(mut self, opts: &ResponseOptions) -> Self {
        self.thinking_requested = opts.thinking_requested;
        self.stop_sequences = opts.stop_sequences.clone();
        self.hold_back = self
            .stop_sequences
            .iter()
            .map(|s| s.chars().count())
            .max()
            .unwrap_or(0)
            .saturating_sub(1);
        self
    }

    /// True once a stop sequence has fired. The caller must stop reading the
    /// upstream: `stop` was not forwarded, so the model is still generating.
    pub fn stopped(&self) -> bool {
        self.stop_override.is_some()
    }

    /// True once a terminal error event has been emitted. The caller must
    /// stop reading the upstream — nothing may follow the error event.
    pub fn errored(&self) -> bool {
        self.errored
    }

    /// True once a `defer_finish` stream has seen its `finish_reason` and is
    /// waiting for the caller to close it with [`finish_message`]. A transport
    /// error after this point is end-of-stream, not a failed turn: the content
    /// and stop reason are complete.
    pub fn awaiting_finish(&self) -> bool {
        self.defer_finish && self.iteration_stop.is_some() && !self.finished
    }

    /// Emit the terminal error event and mark the stream done.
    ///
    /// The HTTP response is committed — status 200, `text/event-stream` — and
    /// the message may already have blocks on the wire, so neither a status
    /// change nor the happy-path completion would be truthful: a
    /// `message_stop` after a failure tells the client the message
    /// *succeeded*. What is left is Anthropic's terminal error event, and
    /// nothing after it — no block stop, no `message_delta`, no
    /// `message_stop` (Ollama adopted the same shape for errors that arrive
    /// after streaming starts, leaving an open block open). `etype` is the
    /// Anthropic error `type` to report; `api_error` fits everything turnpike
    /// cannot classify further.
    pub fn error_event(&mut self, etype: &str, message: &str) -> Vec<Event> {
        if self.errored || self.finished {
            return Vec::new();
        }
        self.errored = true;
        self.finished = true;
        let mut events = Vec::new();
        // A stream that never opened must still open before it errors, or the
        // client sees an `error` event with no message to attach it to.
        if !self.started {
            self.started = true;
            events.push(Event {
                name: "message_start".into(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": self.id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "usage": {"input_tokens": self.input_estimate, "output_tokens": 0},
                    }
                }),
            });
        }
        events.push(Event {
            name: "error".into(),
            data: json!({
                "type": "error",
                "error": {"type": etype, "message": message},
            }),
        });
        events
    }

    /// Names the gateway executes itself. Their tool calls open
    /// `server_tool_use`, Anthropic's block for a tool the *server* ran.
    pub fn with_server_tools(mut self, names: Vec<String>) -> Self {
        self.server_tools = names;
        self
    }

    /// Leave the message open across iterations, for the middleware loop.
    ///
    /// Without this the first iteration's `finish_reason` would emit
    /// `message_delta`/`message_stop` and end the client's stream after the
    /// model's first search request — the loop could never answer it.
    pub fn defer_finish(mut self, on: bool) -> Self {
        self.defer_finish = on;
        self
    }

    /// Retain the streamed tool calls' ids, names, and argument fragments for
    /// [`emitted_tool_uses`]. Off by default: only review-mode streams need it.
    pub fn capture_tool_uses(mut self, on: bool) -> Self {
        self.capture_tool_uses = on;
        self
    }

    /// The iteration that just finished: its stop reason and its usage.
    ///
    /// Also resets the per-iteration tool map, so the next iteration's
    /// `tool_calls[0]` does not inherit this one's block index.
    pub fn end_iteration(&mut self) -> (Option<String>, Value) {
        self.tools.clear();
        (
            self.iteration_stop.take(),
            self.iteration_usage.take().unwrap_or(Value::Null),
        )
    }

    /// Stamp the Auto mode review's verdicts onto the terminating
    /// `message_delta`. Must be called before `finish`/`finish_message`.
    pub fn set_safeguard_results(&mut self, results: Value) {
        self.safeguard_results = Some(results);
    }

    /// The pending client actions this converter has emitted, as `(id, block)`
    /// pairs in arrival order — what an Auto mode review judges.
    ///
    /// Only genuine `tool_use` blocks: a `server_tool_use` is the gateway's
    /// own trace (a search it executed), not something the client will act
    /// on. `input` is the re-joined argument fragments, parsed; fragments
    /// that never formed valid JSON come back as `{}`, and the turn still
    /// succeeds — a failed parse must never fail the agent's turn.
    pub fn emitted_tool_uses(&self) -> Vec<(String, Value)> {
        let mut entries: Vec<&ToolState> = self.tools.values().collect();
        entries.sort_by_key(|t| t.anthropic_index);
        entries
            .into_iter()
            .filter(|t| !t.server)
            .map(|t| {
                (
                    t.id.clone(),
                    crate::safeguards::tool_use_block(&t.id, &t.name, &t.args),
                )
            })
            .collect()
    }

    /// The terminating `message_delta`'s delta object: the stop reason, plus
    /// the Auto mode review's verdicts when the turn carried them. Takes the
    /// stamp — the field rides exactly one frame, the final one.
    fn take_delta(&mut self, stop: String, seq: Value) -> Value {
        let mut delta = json!({"stop_reason": stop, "stop_sequence": seq});
        if let Some(sr) = self.safeguard_results.take() {
            delta["safeguard_results"] = sr;
        }
        delta
    }

    /// Terminate the message once the loop is done, with usage summed across
    /// every iteration.
    pub fn finish_message(&mut self, stop_reason: &str, usage: &Value) -> String {
        if self.finished {
            return String::new();
        }
        let mut events = Vec::new();
        self.close_open_block(&mut events);
        let (stop, seq) = match self.stop_override.take() {
            Some(seq) => ("stop_sequence".to_string(), json!(seq)),
            None => (stop_reason.to_string(), Value::Null),
        };
        let delta = self.take_delta(stop, seq);
        events.push(Event {
            name: "message_delta".into(),
            data: json!({
                "type": "message_delta",
                "delta": delta,
                "usage": usage,
            }),
        });
        events.push(Event {
            name: "message_stop".into(),
            data: json!({"type": "message_stop"}),
        });
        self.finished = true;
        events
            .iter()
            .map(|e| format_sse(&e.name, &e.data))
            .collect()
    }

    /// Emit a complete text block: start → one `text_delta` → stop.
    ///
    /// Distinct from `emit_block` because Anthropic's text grammar carries the
    /// content in a delta, not in `content_block_start` — a client assembling
    /// from deltas would otherwise see an empty block. The middleware loop uses
    /// this for its placeholder when a turn produced only searches.
    pub fn emit_text_block(&mut self, text: &str) -> Vec<Event> {
        let mut events = Vec::new();
        self.close_open_block(&mut events);
        let idx = self.block_index;
        self.block_index += 1;
        events.push(Event {
            name: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {"type": "text", "text": ""},
            }),
        });
        events.push(Event {
            name: "content_block_delta".into(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "text_delta", "text": text},
            }),
        });
        events.push(Event {
            name: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": idx}),
        });
        events
    }

    /// Emit a complete block: one whose whole payload rides in
    /// `content_block_start`, with no deltas.
    ///
    /// `web_search_tool_result` is the shape this exists for, and it is what
    /// Anthropic's own server-tool grammar does with a search result.
    pub fn emit_block(&mut self, block: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        self.close_open_block(&mut events);
        let idx = self.block_index;
        self.block_index += 1;
        events.push(Event {
            name: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": block,
            }),
        });
        events.push(Event {
            name: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": idx}),
        });
        events
    }

    /// Consume one OpenAI chat chunk, returning the Anthropic events it maps to.
    pub fn process(&mut self, chunk: &Value) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        // An upstream carries its own failures in-band — a data chunk with an
        // `error` field and no choices to translate. The response is
        // committed and may already have blocks on the wire, so the only
        // honest grammar left is a terminal error event; swallowing the chunk
        // would end the stream with a `message_stop` that reported success.
        // Checked before the deferred-finish guard below so a post-finish_reason
        // error chunk still terminates the stream rather than being dropped.
        if let Some((etype, msg)) = in_band_error(chunk) {
            let etype = etype.as_deref().unwrap_or("api_error");
            return self.error_event(etype, &msg);
        }
        if self.defer_finish && self.iteration_stop.is_some() {
            // Past a deferred `finish_reason` the iteration is complete — the
            // non-deferred path drops these chunks via `finished` too. The one
            // exception is a trailing usage-only chunk (`include_usage`
            // ordering), which still refines the held iteration's usage.
            let usage_only = chunk
                .get("choices")
                .and_then(Value::as_array)
                .is_none_or(|c| c.is_empty());
            if usage_only {
                if let Some(u) = chunk.get("usage").filter(|u| !u.is_null()) {
                    self.iteration_usage = Some(anthropic_usage(u));
                }
            }
            return Vec::new();
        }
        let mut events = Vec::new();

        if !self.started {
            self.started = true;
            events.push(Event {
                name: "message_start".into(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": self.id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "usage": {
                            "input_tokens": self.input_estimate,
                            "output_tokens": 0,
                        }
                    }
                }),
            });
        }

        let choice = match chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        {
            Some(c) => c.clone(),
            None => {
                // Usage-only chunk (include_usage): stash the real usage for
                // the terminating message_delta.
                if let Some(u) = chunk.get("usage") {
                    if !u.is_null() {
                        self.usage = Some(u.clone());
                    }
                }
                return events;
            }
        };
        if let Some(u) = chunk.get("usage") {
            if !u.is_null() {
                self.usage = Some(u.clone());
            }
        }
        let delta = choice.get("delta").cloned().unwrap_or(Value::Null);

        // Reasoning deltas (DeepSeek-style) map to Anthropic thinking blocks —
        // but only when the client asked for thinking, and never after a stop
        // sequence has ended the turn (the upstream kept generating past the
        // never-forwarded stop).
        if self.thinking_requested {
            if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() && !self.finished && self.stop_override.is_none() {
                    if !matches!(self.open_block, Some(OpenBlock::Thinking(_))) {
                        // Reasoning that resumes after text or a tool call
                        // opens a NEW thinking block; whatever block is open
                        // must be closed first, or two blocks would be open
                        // at once (Ollama #19110).
                        self.close_open_block(&mut events);
                        let idx = self.block_index;
                        self.block_index += 1;
                        events.push(Event {
                            name: "content_block_start".into(),
                            data: json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "thinking", "thinking": ""},
                            }),
                        });
                        self.open_block = Some(OpenBlock::Thinking(idx));
                        self.thinking_text.clear();
                    }
                    // Accumulated so the block can be closed with a signature
                    // over its own text.
                    self.thinking_text.push_str(reasoning);
                    if let Some(OpenBlock::Thinking(idx)) = self.open_block {
                        events.push(Event {
                            name: "content_block_delta".into(),
                            data: json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": {"type": "thinking_delta", "thinking": reasoning},
                            }),
                        });
                    }
                }
            }
        }

        // Text deltas, held back far enough that a stop sequence straddling two
        // deltas is still detected.
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() && !self.finished && self.stop_override.is_none() {
                self.push_text(text, &mut events);
            }
        }

        // Tool call fragments. Like reasoning and text, ignored once a stop
        // sequence has ended the turn.
        if let Some(calls) = delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .filter(|_| self.stop_override.is_none())
        {
            for call in calls {
                let openai_idx = call.get("index").and_then(Value::as_u64).unwrap_or(0);
                if !self.tools.contains_key(&openai_idx) {
                    // A new tool call closes any open text/thinking/tool block.
                    self.close_open_block(&mut events);
                    let anthropic_index = self.block_index;
                    self.block_index += 1;
                    self.open_block = Some(OpenBlock::Tool(anthropic_index));
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| format!("call_{openai_idx}"));
                    let name = call
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    // A tool the gateway executes is Anthropic's
                    // `server_tool_use`; the client must not be asked to run it.
                    let block_type = if self.server_tools.iter().any(|t| t == name) {
                        "server_tool_use"
                    } else {
                        "tool_use"
                    };
                    // The id, name, and argument fragments are kept alongside
                    // the index only when a review will read them back
                    // (`capture_tool_uses`); otherwise the capture would just
                    // duplicate every call's input in memory.
                    let capture = self.capture_tool_uses;
                    self.tools.insert(
                        openai_idx,
                        ToolState {
                            anthropic_index,
                            id: if capture { id.clone() } else { String::new() },
                            name: if capture {
                                name.to_string()
                            } else {
                                String::new()
                            },
                            server: block_type == "server_tool_use",
                            args: String::new(),
                        },
                    );
                    events.push(Event {
                        name: "content_block_start".into(),
                        data: json!({
                            "type": "content_block_start",
                            "index": anthropic_index,
                            "content_block": {"type": block_type, "id": id, "name": name, "input": {}},
                        }),
                    });
                }
                if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                    if !args.is_empty() {
                        let t = self
                            .tools
                            .get_mut(&openai_idx)
                            .expect("tool state inserted above");
                        let idx = t.anthropic_index;
                        // A fragment for a tool block that a text or reasoning
                        // transition already closed must not emit a delta onto
                        // the stopped index — deltas target only the open block
                        // — nor enter the captured args the reviewer sees. A
                        // provider that interleaves fragments for parallel tool
                        // calls after another tool block opened is dropped here
                        // too: OpenAI-compatible providers stream tool calls
                        // sequentially in practice, and a closed block cannot
                        // be reopened in Anthropic's grammar.
                        if matches!(self.open_block, Some(OpenBlock::Tool(i)) if i == idx) {
                            if self.capture_tool_uses {
                                t.args.push_str(args);
                            }
                            events.push(Event {
                                name: "content_block_delta".into(),
                                data: json!({
                                    "type": "content_block_delta",
                                    "index": idx,
                                    "delta": {"type": "input_json_delta", "partial_json": args},
                                }),
                            });
                        }
                    }
                }
            }
        }

        // Finish.
        if let Some(finish) = choice.get("finish_reason") {
            if finish.is_null() {
                return events;
            }
            self.close_open_block(&mut events);
            // A gateway-executed `server_tool_use` is not a client tool the
            // turn is waiting on — only a client `tool_use` makes it `tool_use`.
            let has_tools = self.tools.values().any(|t| !t.server);
            // A stop sequence that fired in this same chunk wins over
            // `finish_reason`: `stop` was never forwarded, so the upstream's
            // `"stop"` says nothing about *why* it stopped. Under
            // `defer_finish` the override stays in place — `finish_message`
            // reads it back so the terminating delta carries the matched text.
            let (stop, seq) = if self.defer_finish {
                let stop = if self.stop_override.is_some() {
                    "stop_sequence".to_string()
                } else {
                    super::map_finish(finish.as_str(), has_tools).to_string()
                };
                (stop, Value::Null)
            } else {
                match self.stop_override.take() {
                    Some(seq) => ("stop_sequence".to_string(), json!(seq)),
                    None => (
                        super::map_finish(finish.as_str(), has_tools).to_string(),
                        Value::Null,
                    ),
                }
            };
            let usage = chunk
                .get("usage")
                .filter(|u| !u.is_null())
                .cloned()
                .or_else(|| self.usage.take())
                .unwrap_or(Value::Null);
            // Anthropic semantics via the shared splitter: `input_tokens` is
            // the uncached remainder, `cache_read_input_tokens` the reads —
            // omitted entirely when the upstream reported no cache data.
            let (input, cached, output) = super::split_usage(&usage);
            let usage_out = anthropic_usage(&usage);
            // One usage line per path, through the shared shape (see
            // `log_usage_trace`): the live loop logs per iteration, since its
            // message stays open across search rounds; a plain stream logs
            // once, at its finish.
            if self.defer_finish {
                super::log_usage_trace(input, cached, output, "bridge: iteration usage");
                self.iteration_stop = Some(stop);
                self.iteration_usage = Some(usage_out);
                return events;
            }
            super::log_usage_trace(input, cached, output, "bridge: turn usage");
            let delta = self.take_delta(stop, seq);
            events.push(Event {
                name: "message_delta".into(),
                data: json!({
                    "type": "message_delta",
                    "delta": delta,
                    "usage": usage_out,
                }),
            });
            events.push(Event {
                name: "message_stop".into(),
                data: json!({"type": "message_stop"}),
            });
            self.finished = true;
        }

        events
    }

    /// Close out the stream if the upstream ended without a finish_reason.
    pub fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        let mut events = Vec::new();
        self.close_open_block(&mut events);
        let (stop, seq) = match self.stop_override.take() {
            Some(seq) => ("stop_sequence".to_string(), json!(seq)),
            None => ("end_turn".to_string(), Value::Null),
        };
        let delta = self.take_delta(stop, seq);
        events.push(Event {
            name: "message_delta".into(),
            data: json!({
                "type": "message_delta",
                "delta": delta,
                "usage": {"input_tokens": self.input_estimate, "output_tokens": 0},
            }),
        });
        events.push(Event {
            name: "message_stop".into(),
            data: json!({"type": "message_stop"}),
        });
        self.finished = true;
        events
            .iter()
            .map(|e| format_sse(&e.name, &e.data))
            .collect()
    }

    /// Append upstream text and emit as much of it as is safe to emit.
    fn push_text(&mut self, text: &str, events: &mut Vec<Event>) {
        self.pending_text.push_str(text);
        if !self.stop_sequences.is_empty() {
            if let Some((at, matched)) = earliest_stop(&self.pending_text, &self.stop_sequences) {
                // The turn ends here, and the sequence itself is not part of
                // the answer — exactly Anthropic's server-side behavior.
                let head: String = self.pending_text[..at].to_string();
                self.pending_text.clear();
                self.stop_override = Some(matched);
                self.emit_text(&head, events);
                return;
            }
        }
        let chars: Vec<char> = self.pending_text.chars().collect();
        if chars.len() > self.hold_back {
            let split = chars.len() - self.hold_back;
            let emit: String = chars[..split].iter().collect();
            self.pending_text = chars[split..].iter().collect();
            self.emit_text(&emit, events);
        }
    }

    /// Emit text into the open text block, opening one if needed.
    fn emit_text(&mut self, text: &str, events: &mut Vec<Event>) {
        if text.is_empty() {
            return;
        }
        let idx = match self.open_block {
            Some(OpenBlock::Text(i)) => i,
            _ => {
                // Close whatever block is open — a thinking block (its
                // signature delta rides the stop) or a tool block — before
                // opening text. Not `close_open_block`: a held-back tail in
                // `pending_text` belongs to this new text block, after `text`.
                self.close_block(events);
                let i = self.block_index;
                self.block_index += 1;
                events.push(Event {
                    name: "content_block_start".into(),
                    data: json!({
                        "type": "content_block_start",
                        "index": i,
                        "content_block": {"type": "text", "text": ""},
                    }),
                });
                self.open_block = Some(OpenBlock::Text(i));
                i
            }
        };
        events.push(Event {
            name: "content_block_delta".into(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "text_delta", "text": text},
            }),
        });
    }

    /// Flush the held-back text tail as its own complete text block.
    fn flush_pending_text_block(&mut self, events: &mut Vec<Event>) {
        if self.pending_text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pending_text);
        let idx = self.block_index;
        self.block_index += 1;
        events.push(Event {
            name: "content_block_start".into(),
            data: json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {"type": "text", "text": ""},
            }),
        });
        events.push(Event {
            name: "content_block_delta".into(),
            data: json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "text_delta", "text": text},
            }),
        });
        events.push(Event {
            name: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": idx}),
        });
    }

    /// Close the open block, with its signature and any held-back text tail
    /// that belongs to it (a text block takes the tail into the closing
    /// block; held text that never had a text block — a short answer under
    /// the stop-sequence hold-back, or text held while a reasoning or tool
    /// block was open — becomes its own complete text block after the stop).
    fn close_open_block(&mut self, events: &mut Vec<Event>) {
        let was_text = matches!(self.open_block, Some(OpenBlock::Text(_)));
        self.close_block(events);
        if !was_text {
            self.flush_pending_text_block(events);
        }
    }

    fn close_block(&mut self, events: &mut Vec<Event>) {
        let Some(block) = self.open_block.take() else {
            return;
        };
        let is_thinking = matches!(block, OpenBlock::Thinking(_));
        let is_text = matches!(block, OpenBlock::Text(_));
        let idx = match block {
            OpenBlock::Thinking(i) | OpenBlock::Text(i) | OpenBlock::Tool(i) => i,
        };
        // The held-back tail belongs to the block being closed, so it is
        // emitted here rather than through `emit_text`, which would reopen it.
        if is_text && !self.pending_text.is_empty() {
            let text = std::mem::take(&mut self.pending_text);
            events.push(Event {
                name: "content_block_delta".into(),
                data: json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "text_delta", "text": text},
                }),
            });
        }
        // A thinking block completes with a `signature_delta` in Anthropic's
        // grammar. The bridge has no real signature to carry, so this is a
        // clearly synthetic one — see `synthetic_signature`.
        if is_thinking && !self.thinking_text.is_empty() {
            events.push(Event {
                name: "content_block_delta".into(),
                data: json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {
                        "type": "signature_delta",
                        "signature": synthetic_signature(&self.thinking_text),
                    },
                }),
            });
            self.thinking_text.clear();
        }
        events.push(Event {
            name: "content_block_stop".into(),
            data: json!({"type": "content_block_stop", "index": idx}),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(delta: Value, finish: Option<&str>) -> Value {
        json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish.map(|f| json!(f))
            }]
        })
    }

    fn event_bodies(events: &[Event]) -> Vec<(String, Value)> {
        events
            .iter()
            .map(|e| (e.name.clone(), e.data.clone()))
            .collect()
    }

    #[test]
    fn text_stream_produces_full_event_sequence() {
        let mut c = StreamConverter::new("msg_1".into(), "claude-sonnet-5".into(), 42);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"role": "assistant"}), None)));
        all.extend(c.process(&chunk(json!({"content": "Hel"}), None)));
        all.extend(c.process(&chunk(json!({"content": "lo"}), None)));
        all.extend(c.process(&chunk(json!({}), Some("stop"))));
        let seq: Vec<String> = event_bodies(&all).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            seq,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        let (name, data) = event_bodies(&all)[0].clone();
        assert_eq!(name, "message_start");
        assert_eq!(data["message"]["usage"]["input_tokens"], 42);

        let (_, delta1) = event_bodies(&all)[2].clone();
        assert_eq!(delta1["delta"]["text"], "Hel");
        let (_, delta2) = event_bodies(&all)[3].clone();
        assert_eq!(delta2["delta"]["text"], "lo");
    }

    #[test]
    fn tool_call_fragments_accumulate_into_input_json_delta() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_9", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}),
            None,
        )));
        all.extend(c.process(&chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"Paris\"}"}}]}),
            None,
        )));
        all.extend(c.process(&chunk(json!({}), Some("tool_calls"))));

        let seq: Vec<String> = event_bodies(&all).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            seq,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        let (_, start) = event_bodies(&all)[1].clone();
        assert_eq!(start["content_block"]["type"], "tool_use");
        assert_eq!(start["content_block"]["id"], "call_9");
        assert_eq!(start["content_block"]["name"], "get_weather");
        let (_, frag1) = event_bodies(&all)[2].clone();
        assert_eq!(frag1["delta"]["partial_json"], "{\"city\":");
        let (_, frag2) = event_bodies(&all)[3].clone();
        assert_eq!(frag2["delta"]["partial_json"], "\"Paris\"}");
        let (_, message_delta) = event_bodies(&all)[5].clone();
        assert_eq!(message_delta["delta"]["stop_reason"], "tool_use");
    }

    /// The thinking-requested options, which is what gates the block.
    fn wants_thinking() -> ResponseOptions {
        ResponseOptions {
            thinking_requested: true,
            ..Default::default()
        }
    }

    #[test]
    fn reasoning_content_maps_to_thinking_then_text() {
        let mut c =
            StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&wants_thinking());
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"reasoning_content": "hmm"}), None)));
        all.extend(c.process(&chunk(json!({"content": "answer"}), None)));
        all.extend(c.process(&chunk(json!({}), Some("stop"))));

        let seq: Vec<String> = event_bodies(&all).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            seq,
            vec![
                "message_start",
                "content_block_start", // thinking
                "content_block_delta", // thinking_delta
                "content_block_delta", // signature_delta, before the block closes
                "content_block_stop",  // thinking closed
                "content_block_start", // text
                "content_block_delta", // text
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        let (_, think_start) = event_bodies(&all)[1].clone();
        assert_eq!(think_start["content_block"]["type"], "thinking");
        let (_, think_delta) = event_bodies(&all)[2].clone();
        assert_eq!(think_delta["delta"]["type"], "thinking_delta");
        // Anthropic completes a thinking block with a signature_delta. The
        // bridge has no real signature, so this one is clearly synthetic.
        let (_, sig) = event_bodies(&all)[3].clone();
        assert_eq!(sig["delta"]["type"], "signature_delta");
        assert!(
            sig["delta"]["signature"].as_str().unwrap().len() > 20,
            "signature should be a base64 digest, got {:?}",
            sig["delta"]["signature"]
        );
        let (_, text_delta) = event_bodies(&all)[6].clone();
        assert_eq!(text_delta["delta"]["text"], "answer");
    }

    #[test]
    fn reasoning_after_text_opens_a_new_thinking_block() {
        // Ollama #19110: a provider that streams reasoning again after text
        // must get a fresh thinking block, with the text block closed first.
        let mut c =
            StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&wants_thinking());
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"reasoning_content": "first"}), None)));
        all.extend(c.process(&chunk(json!({"content": "answer"}), None)));
        all.extend(c.process(&chunk(json!({"reasoning_content": "again"}), None)));
        all.extend(c.process(&chunk(json!({}), Some("stop"))));

        let bodies = event_bodies(&all);
        let starts: Vec<usize> = bodies
            .iter()
            .enumerate()
            .filter(|(_, (n, _))| n == "content_block_start")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            starts.len(),
            3,
            "thinking, text, then a second thinking block: {bodies:?}"
        );
        assert_eq!(bodies[starts[0]].1["content_block"]["type"], "thinking");
        assert_eq!(bodies[starts[0]].1["index"], 0);
        assert_eq!(bodies[starts[1]].1["content_block"]["type"], "text");
        assert_eq!(bodies[starts[1]].1["index"], 1);
        assert_eq!(bodies[starts[2]].1["content_block"]["type"], "thinking");
        assert_eq!(bodies[starts[2]].1["index"], 2);
        // The text block is closed before the late thinking block opens.
        let text_stop = bodies
            .iter()
            .position(|(n, d)| n == "content_block_stop" && d["index"] == 1)
            .expect("text block stopped");
        assert!(
            text_stop < starts[2],
            "text block closes before the late thinking block opens"
        );
        let late = bodies
            .iter()
            .find(|(n, d)| n == "content_block_delta" && d["delta"]["thinking"] == "again")
            .expect("late thinking_delta emitted");
        assert_eq!(late.1["index"], 2);
    }

    #[test]
    fn reasoning_or_text_after_a_tool_call_closes_the_tool_block_first() {
        // Ollama #19110: tool_use then reasoning, or text after a tool call —
        // the tool block is stopped before the next block opens.
        for (followup, think, block_type) in [
            (json!({"reasoning_content": "hmm"}), true, "thinking"),
            (json!({"content": "done"}), false, "text"),
        ] {
            let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
            if think {
                c = c.with_options(&wants_thinking());
            }
            let mut all = Vec::new();
            all.extend(c.process(&chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_9", "type": "function",
                    "function": {"name": "Bash", "arguments": "{\"command\":\"ls\"}"}}]}),
                None,
            )));
            all.extend(c.process(&chunk(followup, None)));
            let bodies = event_bodies(&all);
            let tool_stop = bodies
                .iter()
                .position(|(n, d)| n == "content_block_stop" && d["index"] == 0)
                .expect("tool block stopped");
            let next_start = bodies
                .iter()
                .position(|(n, d)| {
                    n == "content_block_start" && d["content_block"]["type"] == block_type
                })
                .expect("follow-up block opened");
            assert!(
                tool_stop < next_start,
                "{block_type} block opens after the tool block closes: {bodies:?}"
            );
            assert_eq!(bodies[next_start].1["index"], 1);
        }
    }

    #[test]
    fn late_tool_fragments_do_not_target_a_closed_block() {
        // Content or reasoning closes a tool block; a later argument fragment
        // for that tool must not emit an `input_json_delta` onto the stopped
        // block (the API allows deltas only for the open block).
        for (interrupt, think) in [
            (json!({"content": "note"}), false),
            (json!({"reasoning_content": "hmm"}), true),
        ] {
            let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).capture_tool_uses(true);
            if think {
                c = c.with_options(&wants_thinking());
            }
            let mut all = Vec::new();
            all.extend(c.process(&chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_9", "type": "function",
                    "function": {"name": "Bash", "arguments": "{\"command\":"}}]}),
                None,
            )));
            // A chunk carrying both the interrupting delta and a fragment for
            // the (now closed) tool index.
            let mut mixed = interrupt;
            mixed["tool_calls"] = json!([{"index": 0, "function": {"arguments": "\"ls\"}"}}]);
            all.extend(c.process(&chunk(mixed, None)));
            all.extend(c.process(&chunk(json!({}), Some("stop"))));

            let bodies = event_bodies(&all);
            let tool_stop = bodies
                .iter()
                .position(|(n, d)| n == "content_block_stop" && d["index"] == 0)
                .expect("tool block stopped");
            assert!(
                !bodies
                    .iter()
                    .skip(tool_stop + 1)
                    .any(|(n, d)| { n == "content_block_delta" && d["index"] == 0 }),
                "no delta may target the stopped index 0: {bodies:?}"
            );
            // The late fragment never reached the client, so the reviewer's
            // captured args must not include it either.
            let uses = c.emitted_tool_uses();
            assert_eq!(uses.len(), 1);
            assert_eq!(uses[0].1["input"], json!({}));
        }
    }

    #[test]
    fn thinking_is_dropped_unless_the_request_asked_for_it() {
        // The upstream returns reasoning_content on essentially every call, so
        // an ungated converter surfaces thinking to a client that never asked —
        // including one that sent `thinking: {type: "disabled"}`.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"reasoning_content": "hmm"}), None)));
        all.extend(c.process(&chunk(json!({"content": "answer"}), None)));
        all.extend(c.process(&chunk(json!({}), Some("stop"))));

        let seq: Vec<String> = event_bodies(&all).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            seq,
            vec![
                "message_start",
                "content_block_start", // text — no thinking block at all
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        let (_, start) = event_bodies(&all)[1].clone();
        assert_eq!(start["content_block"]["type"], "text");
    }

    #[test]
    fn held_back_text_that_never_opened_a_block_is_still_emitted() {
        // An answer no longer than the stop-sequence hold-back never opened a
        // text block; the pending tail must still reach the client at finish.
        let opts = ResponseOptions {
            stop_sequences: vec!["BANANA".into()],
            ..Default::default()
        };
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&opts);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"content": "hi"}), None)));
        all.extend(c.process(&chunk(json!({}), Some("stop"))));
        let text: String = all
            .iter()
            .filter(|e| e.name == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "hi");
        let bodies = event_bodies(&all);
        assert!(bodies
            .iter()
            .any(|(n, d)| n == "content_block_stop" && d["index"] == 0));
    }

    #[test]
    fn content_and_reasoning_after_a_stop_sequence_hit_are_ignored() {
        // `stop` is matched locally and never forwarded, so the upstream keeps
        // generating past the hit — nothing past it may enter the message.
        let opts = ResponseOptions {
            thinking_requested: true,
            stop_sequences: vec!["BANANA".into()],
        };
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&opts);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"content": "hello BANANA"}), None)));
        assert!(c.stopped());
        all.extend(c.process(&chunk(
            json!({"content": " leaked", "reasoning_content": "late"}),
            None,
        )));
        let tail = c.finish();
        let text: String = all
            .iter()
            .filter(|e| e.name == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "hello ");
        assert!(!tail.contains("leaked"), "nothing past the hit: {tail}");
        let leaked: Vec<String> = all
            .iter()
            .map(|e| e.data.to_string())
            .filter(|s| s.contains("late"))
            .collect();
        assert!(leaked.is_empty(), "no post-stop reasoning: {leaked:?}");
    }

    #[test]
    fn server_tool_calls_do_not_count_as_client_tools_for_the_stop_reason() {
        // With server tools configured (the live search loop), a turn whose
        // only call is a gateway-executed web_search has no client `tool_use`
        // to run — `finish_reason: "tool_calls"` must not report `tool_use`.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0)
            .with_server_tools(vec!["web_search".into()]);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_ws", "type": "function",
                "function": {"name": "web_search", "arguments": "{\"query\":\"x\"}"}}]}),
            None,
        )));
        all.extend(c.process(&chunk(json!({}), Some("tool_calls"))));
        let (_, delta) = event_bodies(&all)
            .into_iter()
            .rev()
            .find(|(n, _)| n == "message_delta")
            .unwrap();
        assert_eq!(delta["delta"]["stop_reason"], "end_turn");
    }

    #[test]
    fn stop_sequence_truncates_and_reports_the_match() {
        // The bridge does not forward `stop` upstream (OpenAI strips the
        // sequence from the text it returns), so the hit is recovered here.
        let opts = ResponseOptions {
            stop_sequences: vec!["BANANA".into()],
            ..Default::default()
        };
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&opts);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"content": "one two "}), None)));
        all.extend(c.process(&chunk(json!({"content": "BANANA three four"}), None)));
        assert!(c.stopped(), "the caller must stop reading the upstream");

        let tail = c.finish();
        let seq: Vec<String> = event_bodies(&all).into_iter().map(|(n, _)| n).collect();
        // "BANANA" straddled the two deltas and was held back, not emitted.
        let text: String = all
            .iter()
            .filter(|e| e.name == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "one two ");
        assert_eq!(seq[0], "message_start");
        assert!(tail.contains(r#""stop_reason":"stop_sequence""#));
        assert!(tail.contains(r#""stop_sequence":"BANANA""#));
        assert!(!tail.contains("three"), "nothing past the match is emitted");
    }

    #[test]
    fn a_stop_sequence_that_never_fires_leaves_end_turn() {
        // The hold-back must not swallow the tail: with no match, everything
        // still arrives, in order.
        let opts = ResponseOptions {
            stop_sequences: vec!["BANANA".into()],
            ..Default::default()
        };
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).with_options(&opts);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(json!({"content": "one two "}), None)));
        all.extend(c.process(&chunk(json!({"content": "three"}), None)));
        let tail = c.finish();
        let text: String = all
            .iter()
            .filter(|e| e.name == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "one two ");
        // The held-back tail is flushed by `finish()`, which frames it as SSE —
        // so the remainder is asserted there, not in the delta text above.
        assert!(
            tail.contains(r#""text":"three""#),
            "the held-back tail must still be emitted: {tail}"
        );
        assert!(tail.contains(r#""stop_reason":"end_turn""#));
    }

    #[test]
    fn finish_uses_provider_usage_from_usage_only_chunk() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let _ = c.process(&chunk(json!({"content": "x"}), None));
        // include_usage sends a final choices-less chunk with real usage.
        let _ = c.process(&json!({
            "id": "chatcmpl-1", "choices": [],
            "usage": {"prompt_tokens": 100, "completion_tokens": 5}
        }));
        let all = c.process(&chunk(json!({}), Some("stop")));
        let (_, message_delta) = event_bodies(&all)
            .into_iter()
            .rev()
            .find(|(n, _)| n == "message_delta")
            .unwrap();
        assert_eq!(message_delta["usage"]["input_tokens"], 100);
        assert_eq!(message_delta["usage"]["output_tokens"], 5);
    }

    #[test]
    fn streamed_usage_reports_the_uncached_remainder() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let _ = c.process(&chunk(json!({"content": "x"}), None));
        // include_usage sends a final choices-less chunk; a cached read rides
        // alongside it there.
        let _ = c.process(&json!({
            "id": "chatcmpl-1", "choices": [],
            "usage": {"prompt_tokens": 100, "completion_tokens": 5,
                      "prompt_tokens_details": {"cached_tokens": 84}}
        }));
        let all = c.process(&chunk(json!({}), Some("stop")));
        let (_, message_delta) = event_bodies(&all)
            .into_iter()
            .rev()
            .find(|(n, _)| n == "message_delta")
            .unwrap();
        // Anthropic semantics: the remainder only, reads reported separately.
        assert_eq!(message_delta["usage"]["input_tokens"], 16);
        assert_eq!(message_delta["usage"]["cache_read_input_tokens"], 84);
        assert_eq!(message_delta["usage"]["output_tokens"], 5);
    }

    #[test]
    fn an_in_band_error_chunk_becomes_the_terminal_error_event() {
        // Upstream runners report failures in-band: a data chunk with an
        // `error` field and no choices. Swallowing it would end the stream
        // with a message_stop that reported success.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let _ = c.process(&chunk(json!({"content": "Pa"}), None));
        let all = c.process(&json!({
            "error": {"message": "model runner has unexpectedly stopped", "type": "provider_error"}
        }));
        // Exactly one event, the terminal one — no block stop, no
        // message_delta, no message_stop may follow.
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "error");
        assert_eq!(all[0].data["type"], "error");
        // The upstream named its own error type; it passes through.
        assert_eq!(all[0].data["error"]["type"], "provider_error");
        assert_eq!(
            all[0].data["error"]["message"],
            "model runner has unexpectedly stopped"
        );
        // The stream is done: `finish` is a no-op, so no completion event can
        // sneak in after the error.
        assert!(c.errored());
        assert_eq!(c.finish(), "");
    }

    #[test]
    fn a_bare_string_error_still_terminates_with_api_error() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0);
        let _ = c.process(&chunk(json!({"content": "x"}), None));
        let all = c.process(&json!({"error": "model runner has unexpectedly stopped"}));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "error");
        // No named type falls back to api_error, what turnpike reports for
        // everything it cannot classify further.
        assert_eq!(all[0].data["error"]["type"], "api_error");
        assert_eq!(c.finish(), "");
    }

    #[test]
    fn an_error_before_the_stream_started_still_opens_the_message() {
        // A client never sees a bare `error` event with no message to attach
        // it to — the stream must open first, even when the failure is the
        // very first chunk.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 7);
        let all = c.process(&json!({"error": "boom"}));
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["message_start", "error"]);
        assert_eq!(all[0].data["message"]["usage"]["input_tokens"], 7);
        // Idempotent, like finish(): a second terminal error is a no-op.
        assert!(c.error_event("api_error", "boom").is_empty());
        assert_eq!(c.finish(), "");
    }

    #[test]
    fn finish_closes_unclosed_stream() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 7);
        let _ = c.process(&chunk(json!({"content": "partial"}), None));
        let tail = c.finish();
        assert!(tail.contains("content_block_stop"));
        assert!(tail.contains("message_stop"));
        assert!(tail.contains("\"input_tokens\":7"));
        // Idempotent.
        assert_eq!(c.finish(), "");
    }

    #[test]
    fn sse_framing_is_anthropic_shaped() {
        let framed = format_sse("message_stop", &json!({"type": "message_stop"}));
        assert_eq!(
            framed,
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
    }

    #[test]
    fn deferred_finish_keeps_the_matched_stop_sequence_and_trailing_usage() {
        // Two properties of the deferred (review-mode) finish that the plain
        // path gets from emitting immediately: the matched stop sequence is
        // still reported, and a trailing usage-only chunk (`include_usage`
        // ordering, arriving after finish_reason) refines the held usage.
        let opts = ResponseOptions {
            thinking_requested: false,
            stop_sequences: vec!["STOP".into()],
        };
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0)
            .with_options(&opts)
            .defer_finish(true);
        let _ = c.process(&chunk(json!({"content": "hi STOP"}), None));
        let _ = c.process(&chunk(json!({}), Some("stop")));
        // After the deferred finish, stray content is dropped and the trailing
        // usage-only chunk still lands.
        assert!(c
            .process(&chunk(json!({"content": "late"}), None))
            .is_empty());
        let _ = c.process(&json!({
            "id": "chatcmpl-1", "choices": [],
            "usage": {"prompt_tokens": 9, "completion_tokens": 4}
        }));
        let (stop, usage) = c.end_iteration();
        assert_eq!(stop.as_deref(), Some("stop_sequence"));
        assert_eq!(usage["input_tokens"], 9);
        assert_eq!(usage["output_tokens"], 4);
        c.set_safeguard_results(json!([]));
        let tail = c.finish_message(stop.as_deref().unwrap_or("end_turn"), &usage);
        assert!(
            tail.contains(r#""stop_reason":"stop_sequence""#),
            "got: {tail}"
        );
        assert!(tail.contains(r#""stop_sequence":"STOP""#), "got: {tail}");
    }

    #[test]
    fn a_post_finish_in_band_error_still_terminates_as_an_error() {
        // The deferred-finish guard must not swallow an in-band error chunk
        // that arrives after finish_reason — the upstream is reporting a
        // failure, not trailing usage.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0).defer_finish(true);
        let _ = c.process(&chunk(json!({"content": "hi"}), Some("stop")));
        assert!(c.awaiting_finish());
        let all = c.process(&json!({
            "error": {"message": "overloaded", "type": "overloaded_error"}
        }));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "error");
        assert_eq!(all[0].data["error"]["type"], "overloaded_error");
        assert!(c.errored());
    }

    #[test]
    fn safeguard_results_ride_the_terminating_message_delta() {
        // The review runs after the last block is on the wire and before the
        // terminating frame: with `defer_finish`, the caller classifies, sets
        // the stamp, and `finish_message` carries it in the delta.
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0)
            .defer_finish(true)
            .capture_tool_uses(true);
        let mut all = Vec::new();
        all.extend(c.process(&chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_9", "type": "function",
                "function": {"name": "Bash", "arguments": "{\"command\":\"ls\"}"}}]}),
            None,
        )));
        all.extend(c.process(&chunk(json!({}), Some("tool_calls"))));
        // The finish_reason chunk deferred: no terminating frame yet.
        assert!(!all.iter().any(|e| e.name == "message_delta"));

        // The tool map must be read before `end_iteration` clears it.
        let tool_uses = c.emitted_tool_uses();
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].0, "call_9");
        assert_eq!(tool_uses[0].1["input"]["command"], "ls");

        let (stop, usage) = c.end_iteration();
        assert_eq!(stop.as_deref(), Some("tool_use"));
        c.set_safeguard_results(json!([{"type": "dangerous_tool_use"}]));
        let tail = c.finish_message(stop.as_deref().unwrap_or("end_turn"), &usage);
        assert!(tail.contains("\"safeguard_results\""), "got: {tail}");
        assert!(tail.contains(r#""stop_reason":"tool_use""#));
        // The stamp rides exactly one frame: a second finish emits nothing.
        assert_eq!(c.finish_message("end_turn", &usage), "");
    }

    #[test]
    fn emitted_tool_uses_exclude_gateway_executed_calls() {
        let mut c = StreamConverter::new("msg_1".into(), "m".into(), 0)
            .with_server_tools(vec!["web_search".into()])
            .capture_tool_uses(true);
        let _ = c.process(&chunk(
            json!({"tool_calls": [
                {"index": 0, "id": "call_ws", "type": "function",
                 "function": {"name": "web_search", "arguments": "{\"query\":\"x\"}"}},
                {"index": 1, "id": "call_9", "type": "function",
                 "function": {"name": "Bash", "arguments": "{\"command\":\"ls\"}"}}
            ]}),
            None,
        ));
        let uses = c.emitted_tool_uses();
        assert_eq!(uses.len(), 1, "only the client-executable call: {uses:?}");
        assert_eq!(uses[0].0, "call_9");
        assert_eq!(uses[0].1["name"], "Bash");
    }
}
