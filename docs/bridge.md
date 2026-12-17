# The Anthropic ↔ OpenAI spec bridge

When a Claude-spec client (Claude Code / Desktop speaking `/v1/messages`)
targets a route whose provider speaks the OpenAI spec (e.g. the DeepSeek/GLM/
Kimi catalog on OpenCode Go), the gateway translates instead of proxying.
This module — `src/translate/mod.rs` (non-streaming) and
`src/translate/stream.rs` (streaming) — is the same blueprint as Ollama's
`anthropic` crate: **total conversion at the edges, native passthrough inside.**

There is exactly one bridge direction. An OpenAI-spec client against an
Anthropic-spec provider is a 400 from `forward()` — the reverse translation
is not implemented (see [architecture.md](architecture.md)).

## Request translation: `request_to_openai`

`request_to_openai(anthropic_body, upstream_model)` maps an Anthropic
Messages body to an OpenAI chat-completions body. `model` is the already
remapped upstream id — the client's id never reaches the provider.

### Structural mapping

| Anthropic | OpenAI |
| --- | --- |
| top-level `system` (string or text blocks) | a `role: "system"` message at position 0 (blocks joined with `\n`) |
| assistant `thinking` blocks | `reasoning_content` on the assistant message (kept so reasoning-focused providers can see their own previous reasoning in history) |
| `tool_use` blocks | `tool_calls` with `arguments` JSON-stringified |
| `tool_result` / `web_search_tool_result` blocks | a separate `role: "tool"` message carrying `tool_call_id` (see ordering below) |
| image blocks (`base64` or `url` source) | `image_url` content parts (`data:<media_type>;base64,…` / plain url) |
| `max_tokens`, `temperature`, `top_p`, `stop_sequences` | `max_tokens`, `temperature`, `top_p` — `stop` is **not** forwarded (matched locally, see below) |
| `stream: true` | `stream: true` **plus** `stream_options: { include_usage: true }` so the provider emits a final usage chunk |

**Tool-result ordering:** Anthropic's `tool_result` blocks arrive inside a
following *user* message; OpenAI expects `role: "tool"` messages directly
after the assistant's `tool_calls`. `translate_message` therefore *prepends*
the tool messages before the user text and emits **no empty user message** for
a turn that contained nothing but tool results.

**Tool-result content is flattened to text.** A `tool_result` whose `content`
is an array contributes its `text` blocks joined by `\n`; any other block type
— an `image`, most commonly, as Claude Code's Read returns — contributes a
short `[<type>]` marker (`[image]`) rather than being dropped, so the upstream
is never told a tool returned nothing when it returned something the text
bridge cannot carry. A genuinely empty result (`""` or `[]`) stays empty.

### Tools and tool_choice

Anthropic tool declarations become `type: "function"` tools with the
`input_schema` carried verbatim. **Server tools** (`web_search`-family — types
and names starting `web_search`) carry no `input_schema`, because they were
designed to be executed *by the provider*. turnpike keeps them and synthesizes a
function schema the model can call:

```json
{ "type": "object", "properties": { "query": { "type": "string", "description": "The web search query" } }, "required": ["query"] }
```

The gateway then intercepts those calls and executes them itself — see
[search.md](search.md).

**Deferred tool loading (Claude Code, Ollama #19578).** A tool declaration
with `defer_loading: true` is still forwarded to the upstream as a normal
function tool — the bridge ignores the flag rather than filtering the tool, so
every declared tool remains callable. A server-side `tool_search_tool_*`
declaration is skipped: the provider would execute the search, which the
bridge cannot do, and the deferred tools are already declared. A
`tool_reference` block inside a `tool_result` renders as the
`[tool_reference]` marker (the tool's definition is already in `tools`). A
`tool_search_tool_result` block in replayed history becomes a `role: "tool"`
message naming the loaded tools (`- <name>` per line), keeping the paired
`server_tool_use` `tool_calls` entry from being orphaned upstream.

`tool_choice` is mapped by `map_tool_choice`: `auto → "auto"`, `none →
"none"`, `any → "required"`, `tool → {"type":"function","function":{"name":…}}`.
Then a guard drops it entirely when the tools list ends up empty or when it is
pinned to a tool the translation dropped — because upstreams hard-400 with
"Tools cannot be empty if tool choice is set to a specific tool" otherwise.
This guard was a live-debugging discovery on the very first `web_search` run:
a client-pinned `{type:"tool", name:"web_search"}` with the server tool
present survived translation.

That pin does not reach the upstream unchanged, though — a *forced* choice
(`"required"`, or a pin to `web_search`) is relaxed to `"auto"` by the search
middleware's `relax_forced_tool_choice()` before its first iteration.
Reasoning-mode providers reject a forced choice outright, and the middleware
executes the search itself rather than letting the client's pin drive it. On
the non-middleware path no such relaxation happens and the mapped choice is
forwarded verbatim. Details in [search.md](search.md).

### Deliberately dropped

`thinking`/`output_config` (no portable OpenAI equivalent), `metadata`, and
per-block `cache_control`. The module documents the reason in-code: upstreams
ignore them, and usage accounting differs anyway — `include_usage` plus real
provider usage is more reliable than a client-side estimate.

## Response translation: `response_to_anthropic`

`response_to_anthropic(openai_body, requested_model, id)` rebuilds an
Anthropic message from a chat-completions response:

| OpenAI | Anthropic |
| --- | --- |
| `choices[0].message.reasoning_content` | a leading `thinking` block |
| `message.content` | a `text` block |
| `message.tool_calls` | `tool_use` blocks (arguments JSON-parsed back into `input`) |
| `finish_reason` | `stop_reason` via `map_finish` (below) |
| `usage.prompt_tokens` / `.completion_tokens` / `.prompt_tokens_details.cached_tokens` | `input_tokens` (the **uncached remainder**) / `output_tokens` / `cache_read_input_tokens` |

`split_usage()` does the mapping, and the semantics are Anthropic's:
`input_tokens` is the uncached remainder — total prompt size is
`input_tokens + cache_read_input_tokens` when the provider reports cache
reads — while OpenAI's `prompt_tokens` is the full logical count, so passing
it through would double-count every cached read. A reported cached count is
clamped into `[0, prompt_tokens]` (an upstream can over-report), and the
`cache_read_input_tokens` key is **omitted entirely** when the upstream
reported no cache data — a reported zero and no data at all stay
distinguishable on the wire.

`map_finish(finish, has_tools)`:

- `"length"` → `"max_tokens"` — outranks `has_tools`: a length-limited turn's
  tool calls are cut off mid-input, and reporting `tool_use` would tell the
  client to execute a truncated call (Ollama #20571),
- `has_tools` (any tool_use in the content) → `"tool_use"` — even if the
  provider said `stop`, a tool call is pending execution,
- `"stop"` or missing → `"end_turn"`.

Message ids come from `new_message_id()` (`msg_<hex>`, derived from
nanoseconds XORed with the pid — time + process uniqueness, mirroring
Ollama's `GenerateMessageID`). Upstream OpenAI error bodies are converted to
the Anthropic error shape by `error_to_anthropic` (message + preserve the
upstream `type` field).

## Streaming: the SSE state machine (`StreamConverter`)

When the client set `stream: true`, the upstream is called in streaming mode
and every chunk passes through `StreamConverter::process()`. It is a small
state machine mirroring Ollama's `StreamConverter`, with one continuous
`block_index` for Anthropic `content_block` indexing and a per-tool map from
the upstream's numeric call `index` to the Anthropic block index.

**Event grammar emitted** (each wrapped by `format_sse` as
`event: <name>\ndata: <json>\n\n`):

```
message_start
content_block_start / content_block_delta / content_block_stop
  (repeated per block, in order: thinking → text → tool_use —
   a late reasoning span opens a fresh thinking block)
message_delta  (stop_reason + usage)
message_stop
error             (terminal: a failure after streaming began ends the stream with it)
```

The grammar has a third terminal besides `message_stop`. The upstream carries
its own failures **in-band** — a data chunk with an `error` field and no
choices — and the response is already committed (status 200,
`text/event-stream`), so no status change is possible. On such a chunk the
converter emits exactly one `error` event and marks the stream done: no block
stop, no `message_delta`, no `message_stop` may follow — a `message_stop`
after a failure would tell the client the message *succeeded*. The error
`type` is the upstream's own when it named one (`{"error": {"type": …}}`),
else `api_error`; a stream that never opened opens with `message_start` first,
so a client never sees a bare `error` event. Mid-body transport failures and
non-2xx re-invocations in the search loop report the same way, with the
status-derived `type` (`anthropic_error_type` — `500..=599 → api_error`,
`529 → overloaded_error`).

**State transitions:**

- `message_start` is emitted once on the first chunk, carrying the locally
  estimated `input_tokens` (from `estimate_tokens`) and `output_tokens: 0`.
- `reasoning_content` deltas open a `thinking` block — closing whatever block
  is open (text or a tool call) first, so a late reasoning span after text or
  tool_use is a new thinking block with the next index (Ollama #19110) — and
  text deltas open a `text` block (closing an open thinking or tool block).
- A **new** tool call by OpenAI index closes whatever block is open and opens
  a `tool_use` block; subsequent fragments for the same index accumulate as
  `input_json_delta` `partial_json`. Tool-call `arguments` arrive split across
  chunks, exactly like Anthropic's own `input_json_delta` in reverse.
  Interleaved fragments for parallel tool calls are not supported: a fragment
  for a block that is no longer open is dropped (OpenAI-compatible providers
  stream tool calls sequentially in practice, and a closed block cannot be
  reopened in Anthropic's grammar).
- Usage-bearing chunks (or a final choices-less chunk from
  `stream_options.include_usage`) are stashed and reported on the terminating
  `message_delta`. If the provider died without a `finish_reason`,
  `finish()` closes the open block and emits `message_delta`/`message_stop`
  with the local estimate — idempotent, so a second call is a no-op.
- `finish_reason` maps through `map_finish` (tool presence computed from the
  open tools map — a client `tool_use` only; a gateway-executed
  `server_tool_use` does not count).

The pipe is a `futures::Stream` chain: upstream chunks → `process` →
`filter_map` of `Event` → `stream::iter`, streamed back as
`text/event-stream`. No chunk is buffered; the Anthropic event stream is
produced incrementally from OpenAI deltas.

## When this module runs

`forward()` in [gateway.md](gateway.md) picks the bridge **only** for
`family == Anthropic && provider spec == OpenAI`. Within the bridge, two
paths diverge (see [proxy.rs](gateway.md)'s `bridge()` and
[search.md](search.md)):

1. **No search middleware** (no `[search]` block, or keyless Exa): a single
   non-streaming or streaming call, translated both ways — the pass-through
   behavior with server tools stripped from the request.
2. **Search middleware configured and a `web_search` tool declared:** the
   agentic loop runs (see [search.md](search.md)). A **non-streaming** client
   gets the buffered loop: all iterations go upstream non-streaming and the
   assembled JSON is the response. A **streaming** client gets the live loop:
   every iteration is streamed from the upstream and forwarded as it arrives,
   `web_search` calls open `server_tool_use` blocks as the model produces
   them, the searches run at that iteration's `finish_reason`, and the
   `web_search_tool_result` blocks are emitted before the loop re-invokes on
   the same SSE stream. Both paths produce the same event grammar; the
   difference is *when* the bytes arrive, and only the streaming path is
   incremental.

Both paths sort their own `Attempt` for the failover walk
([routing.md](routing.md)): a pre-first-byte failure — a single-shot error,
the streaming loop's pre-stream contact, buffered-loop iteration 0 —
classifies by the status the converted error preserves, so `429`/`5xx`
/transport failures fail over; a mid-loop failure past iteration 0 stays
fatal, because the searches are already spent on that target. The converted
error keeps the upstream's status and body
(`upstream_error_response`), so the relayed chain-walk error is the provider's
own message.

Three request-driven response behaviors sit on top of both paths, because the
Anthropic contract makes the response depend on what the request asked for:

- **Thinking is gated on the request.** The upstream returns
  `reasoning_content` on nearly every call, so a thinking block is only
  emitted when the client sent `thinking: {type: "enabled" | "adaptive"}`. An
  absent parameter and `{"type": "disabled"}` both suppress it.
- **`stop_sequences` are matched locally, not forwarded.** OpenAI documents
  that "the returned text will not contain the stop sequence", so once a hit
  fires the evidence is gone — `finish_reason` is `"stop"` for a natural end
  and a stop-sequence hit alike. `request_to_openai` therefore does **not**
  emit `stop`; the bridge keeps the list and truncates, which is what
  Anthropic does server-side. Non-streaming truncates in
  `apply_stop_sequences`; the stream converter holds back
  `max(len(stops)) - 1` characters per delta so a sequence straddling two
  deltas is still detected. The cost is that the model generates a few tokens
  past the sequence, bounded by `max_tokens`. A sequence spanning two adjacent
  *text blocks* is not detected — the search is per block, and a bridged
  answer is one block in practice. Once a hit fires, later reasoning, text and
  tool-call deltas are ignored (the upstream keeps generating past the
  never-forwarded stop), and held-back text that never opened a block is still
  emitted when the block closes.
- **Thinking blocks carry a synthetic `signature`.** The bridge synthesizes
  thinking from `reasoning_content`, so there is no real signature to carry;
  `synthetic_signature()` emits base64 of a SHA-256 over the block's own text,
  prefixed in the hash input with `turnpike-synthetic:` so the value can never
  be mistaken for real provenance. The stream emits it as a `signature_delta`
  before `content_block_stop`, as Anthropic's grammar requires.

Both paths converge on the same translation functions above; only the framing
differs. See [search.md](search.md) for the loop itself.

## Auto mode checks (the safeguards reviewer)

In Auto mode a Claude client sends a top-level `safeguards` field and expects
`safeguard_results` keyed by its `tool_use` ids back. A bridged route cannot
relay that protocol — `request_to_openai` has no slot for `safeguards` (it is
dropped like `metadata`), and every response field the bridge emits is
synthesized. With `[safeguards] review_route` configured, turnpike runs the
review itself: `src/safeguards.rs` holds the pure half (detection, transcript
clipping, classifier request, verdict parsing), `src/proxy.rs` the call and the
injection points. The client-facing contract, verdict schema, fail-soft rules
and per-path behavior are in
[anthropic-compat.md](anthropic-compat.md#auto-mode-checks-the-safeguards-protocol).

**Trigger.** `safeguards::requests_review` keys on a non-null top-level
`safeguards` field — not on `anthropic-beta: dangerous-tool-use-2026-09-03`,
which a session keeps sending after leaving Auto mode. With no `review_route`,
the field is simply dropped and no verdicts are emitted (today's behavior).

**Classifier request.** `classifier_request` builds a plain Anthropic Messages
request — system = the classifier prompt plus the client's `safeguards` value
verbatim; one user message = the clipped transcript + the pending `tool_use`
blocks as exact JSON; `temperature: 0`, `max_tokens: 4096`, no `tools`, no
`safeguards` (no recursion). `classify_via_review_route` sends it as a **leaf
send**, deliberately not through `attempt_target`/`bridge` (which stamp their
own reviews — borrowing them would recurse): an Anthropic-spec review route
gets it through the same `passthrough_request` the spec-match path uses, an
OpenAI-spec one through `request_to_openai` + `send_openai_chat`. Headers are
only `content-type: application/json` plus the provider's own auth/extra
headers, never the caller's credentials. **Single attempt**, bounded by
`[safeguards] timeout_secs` (default 30), reply cap `REVIEW_BODY_LIMIT` (4 MiB).

**Transcript clipping** (`clip_transcript`): each line is clipped to 2,000
chars, the total budget is 24,000 chars (oldest turns drop first, the opening
line is kept, the cut is marked), and tool outputs (`tool_result`,
`web_search_tool_result`) are replaced by a `[tool output omitted]` marker
rather than sent — they are the untrusted input a prompt injection could ride
into the classifier, the same boundary `format_results()` draws for search
results. Thinking blocks are dropped.

**Injection points.**

- **Non-streaming (single-shot and buffered search loop):** after
  `response_to_anthropic`, `stamp_nonstream_review` → `stamp_review` collects
  the assembled response's `tool_use` blocks (`pending_tool_uses`; never
  `server_tool_use`) and stamps `safeguard_results` at the top level.
- **Streaming single-shot (`bridged_stream_response`):** with review mode on,
  the `StreamConverter` is built `.defer_finish(true).capture_tool_uses(true)`.
  Blocks stream immediately; the converter holds the terminating events until
  the upstream is done, `emitted_tool_uses()` returns the client `tool_use`
  blocks it emitted (`server_tool_use` excluded), `set_safeguard_results` puts
  the envelope into the delta, and `finish_message` emits the terminating
  `message_delta` + `message_stop`. Only that final delta waits on the call. A
  stream that already emitted its terminal `error` event emits nothing after
  it (no results are stamped).
- **Live search loop:** the same hooks (`defer_finish`, `capture_tool_uses`);
  at the end of the loop the review runs on the final iteration's client tool
  calls (`final_tools`) and the stamped terminating events are emitted. The
  `server_tool_use` trace blocks are the gateway's own searches, never
  classified.

**Envelope and fail-soft** (`review_envelope` → `safeguards_review`): a turn
with no pending calls gets `available` with an empty `tool_uses` map without a
classifier call (`review_envelope` is the single home of that branch); every
other outcome comes from `safeguards_review` — `available` on parsed verdicts,
per-id `unavailable` (`error` / `timeout`) on a runtime or timeout failure,
`status: {"type": "unsupported"}` on a configuration denial. The envelope
shapes and the full fail-soft rules live in
[anthropic-compat.md](anthropic-compat.md#auto-mode-checks-the-safeguards-protocol);
on a normal message turn the field is never omitted once the client asked, and
every path answers `200` — the review never turns a turn into a 5xx. A turn
that ends in a terminal `error` event or a non-message passthrough body emits
nothing to stamp (forwarded/ended untouched). turnpike never emits Anthropic's
`truncated` verdict. The doctor's `safeguards-review` check warns when bridged
routes exist with no review route configured, or when the named route does not
resolve.
