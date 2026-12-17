# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What turnpike is

turnpike is a minimal local LLM gateway in Rust — a reimplementation of Ollama's Claude
integration (Ollama's `internal/proxy/claude_desktop.go`, `middleware/anthropic.go`,
`ollama launch claude`, and the `WebSearchAnthropicWriter` agentic middleware).

Anthropic- and OpenAI-spec clients (Claude Code, Claude Desktop, SDKs) talk to a single
loopback HTTP endpoint (`127.0.0.1:8710`). The gateway resolves the requested `model` from
`config.toml`, then forwards to any OpenAI- or Anthropic-compatible upstream provider.
It rewrites **only the `model` JSON field** on passthrough — the single conditional exception is
the Auto mode review below — and streams responses by default.

The design documentation lives in `docs/` (see the module map entry for `src/proxy.rs`).

## Commands

```bash
# Configure: providers, routes, keys (keys can be stored encrypted)
turnpike setup

# Run the gateway (refuses to start until a config exists — see `turnpike setup`)
turnpike serve

# Launch Claude Code pinned to a route id (all model tiers → that route)
turnpike launch claude-code --model claude-sonnet-5

# Write the gateway profile into Claude Desktop's configLibrary; --restore reverses it
turnpike launch claude-desktop
turnpike launch claude-desktop --restore

# List configured routes
turnpike routes

# The config as a redacted view — key *tiers*, never key values (--json for the desktop shell)
turnpike config

# What is wrong, and how to fix it (--json for scripting, --live to probe providers)
turnpike doctor

# Ask a configured provider which model ids it advertises (--json for the desktop picker)
turnpike models --provider zen

# Build / test (end users install the prebuilt binary — see install.sh / install.ps1)
cargo build --release
cargo test        # inline #[cfg(test)] modules per file
```

## Module map

- `src/main.rs` — CLI surface (`serve`, `launch`, `routes`, `setup`, `doctor`); tracing setup (env-filter, `info` default, `warn` for `setup`/`doctor`; **logs go to stderr**).
- `src/config.rs` — config load/validate; `Spec` (Anthropic/Openai), `Family` + `family_for_path()`, model `resolve()`; the comments-only starter skeleton (`default_config_text()` — a `[server]` block plus instructions, deliberately not a usable config).
- `src/proxy.rs` — the HTTP server. **The one place everything meets: `forward()`** builds the request pipeline; `bridge()` runs the agentic search middleware.
- `src/translate/mod.rs` — Anthropic↔OpenAI request/response translation (edges only: system↔system, thinking↔reasoning_content, tool_use↔tool_calls, tool_result↔role:"tool", images↔image_url, `tool_choice` mapping).
- `src/translate/stream.rs` — `StreamConverter`: stateful OpenAI SSE→Anthropic SSE (thinking_delta, fragmented tool-call args→`input_json_delta`, real usage from the final choices-less chunk split via `split_usage`, idempotent `finish()`, and the terminal `error` event that ends a stream whose upstream failed after streaming began).
- `src/safeguards.rs` — Auto mode checks (the `safeguards` protocol): pure half only — `requests_review`, `pending_tool_uses`, `tool_use_block`, `clip_transcript` (tool outputs excluded), `classifier_request`, `parse_verdicts`, the `available`/`unsupported`/`unavailable` envelope builders. The classifier call and the injection points live in `src/proxy.rs` (`safeguards_review`, `classify_via_review_route`, `review_envelope`, `stamp_nonstream_review`, `passthrough_review`).
- `src/search/mod.rs` — `SearchProvider` trait + `ExaSearch` / `SearxSearch` implementations; `SearchManager::from_config` (exa needs an API key, searxng/searx keyless).
- `src/models.rs` — `turnpike models --provider <id>`: asks the provider's own `GET /v1/models` with the same key resolution and header injection the proxy uses (`proxy::inject_auth` / `provider_extra_headers`), parses both the Anthropic and OpenAI list shapes, and prints the ids. The desktop Settings model picker drives it with `--json`.
- `src/launch/claude_code.rs` — finds/installs the `claude` binary, spawns it with env vars routing every model tier to one route id.
- `src/launch/claude_desktop.rs` — writes a third-party inference-gateway profile (`00000000-0000-5000-9000-000000000128.json`) into Claude Desktop's configLibrary, with backup/restore and a running-app safety check.
- `src/secrets/` — encrypted key store (`~/.turnpike/`): `Secret`/`StoreCtx`, the pure `resolve_chain` precedence function, `open`/`hydrate`; `file.rs` is the AES-256-GCM `FileStore` (one master key, one `secrets.toml`, one namespace per config path); `memory.rs` is the test fake.
- `src/setup/edit.rs` — comment-preserving `toml_edit` mutations. The whole reason `toml_edit` is a dependency: the document is mutated **in place** and never round-tripped through `Config`/`toml::Value`, or every comment dies on first use.
- `src/setup/cli.rs` — `turnpike config-edit`, the **non-interactive** write surface: the wizard's twin (same `edit::Doc`, same `Plan`, same `commit_doc`), one op per invocation over a JSON session on stdin/stdout. Op refusals are **exit 0** with `"error"` in the reply — the document said no, the invocation was fine; exit 1 is a malformed invocation or unparseable JSON only.
- `src/config_edit.rs` — the `config-edit` **process edge**: the four ways in (`--load`/`--view`/`--validate`/`--op`) and the one place the stdout-is-JSON / stderr-is-`tracing` split is stated. `--view` parses with bare `toml::from_str`, not `load_from_str`, so the invalid starter skeleton still renders.
- `src/setup/mod.rs` — the wizard: menu, staged `Plan`, `commit()`.
- `src/setup/prompt.rs` — **the only module that writes to stdout for input.** If you add a prompt anywhere else, you have broken the stdout/stderr split.
- `src/doctor.rs` — the check list (`CHECK_IDS`) and its human + `--json` renderers. Read-only, non-fatal.
- `src/view.rs` — the config as a **redacted** view for `turnpike config [--json]`: key **tiers**
  only, `extra_headers` by name only. The redaction boundary; see the invariant below.
- `desktop/` — the desktop shell (Tauri v2 + Svelte/TS), a separate crate **outside** the root
  workspace (`exclude = ["desktop"]`, empty `[workspace]` in `desktop/src-tauri/Cargo.toml`).
  It supervises the same `turnpike` binary **and bundles a copy of it** as a `bundle.resources`
  payload (`src/cli_install.rs` installs a CLI to `PATH` — from that payload on Windows, from a
  release download on macOS; `src/update.rs` is the auto-updater) —
  so the crate cannot be built until that payload is staged (`npm run stage-cli` —
  `tauri dev`/`tauri build` now run it for you through `beforeDevCommand`/`beforeBuildCommand`),
  because `tauri-build` hard-errors on the missing resource. Ships **ad-hoc signed** — no Apple account,
  no notarization — from `release.yml`'s desktop jobs, which build after the CLI jobs and consume
  their binaries, so a slow Tauri build cannot cost the CLI its assets. Design in `docs/desktop.md`.

## Key design invariants

- **Passthrough vs Bridge** (`src/proxy.rs`): if the client-requested `model`'s spec matches
  the provider's spec, forward byte-for-byte (model remap + auth injection only). If the client
  is Anthropic-family and the provider is OpenAI-spec, **bridge** (translate). The reverse —
  OpenAI client → Anthropic-spec provider — is deliberately not implemented and returns 400.
  The one conditional exception to byte-for-byte is the Auto mode review below.
- **Auto mode checks (the safeguards reviewer)** (`src/safeguards.rs` + `src/proxy.rs`): a
  Claude client in Auto mode sends a top-level `safeguards` field and expects
  `safeguard_results` keyed by its `tool_use` ids (in the terminating `message_delta`'s delta
  when streaming, top level otherwise). **Keyed on the `safeguards` field, not the
  `anthropic-beta` header** (a session keeps sending the beta after leaving Auto mode). Opt-in:
  no `[safeguards] review_route` → behavior is unchanged (bridged turns drop the field and get
  no verdicts; `doctor`'s `safeguards-review` lint warns when bridged routes exist without one).
  Bridged turns with a review route: `classify_via_review_route` is a **leaf send** (not
  `attempt_target`/`bridge` — those stamp reviews, so borrowing them would recurse), single
  attempt, `timeout_secs` (default 30) cap, review route may be any route (OpenAI-spec rides
  the bridge). Streaming stamps ride `StreamConverter`'s `.defer_finish(true)` +
  `.capture_tool_uses(true)` → `emitted_tool_uses()` → `set_safeguard_results` →
  `finish_message`; non-streaming stamps top level via `stamp_nonstream_review`; the live
  search loop stamps after the loop (`server_tool_use` never classified). Passthrough:
  `passthrough_review` — native non-null `safeguard_results` are forwarded **byte-for-byte**
  (native wins), none at all → `stamp_review` / `passthrough_stream_review` stamps turnpike's
  (non-stream top level; stream only the final `message_delta`, all other events raw bytes;
  parse trouble or >8 MiB frame flips to raw byte-forwarding; a non-stream body-read failure
  before any bytes → retryable 502 eligible for failover). **Fail-soft**: never a 5xx from the
  review, **never omit `safeguard_results`** once asked on a normal message turn (a no-pending
  turn gets `available` with `{}`; a non-message passthrough body or a stream already ended by a
  terminal `error` event has nothing to stamp); classifier error/timeout → per-id `unavailable`
  (`error`/`timeout`); unresolvable route/target/key or 401 → `status: {"type":"unsupported"}`. Tool outputs
  (`tool_result`/`web_search_tool_result`) never reach the classifier prompt — untrusted input,
  same boundary as `format_results()`; transcript clipped 2,000 chars/line, 24,000-char budget,
  opening kept. `truncated` is not emitted.
- **Loopback-only security** (mirrors Ollama): non-loopback `Host` → 403, non-empty `Origin` that
  isn't loopback → 403. Client credentials, hop-by-hop headers, and `accept-encoding` are stripped
  before forwarding; the provider key is injected per request. 64 MiB body limit.
- **Agentic search middleware**: only when `[search]` is configured (a `web_search` server tool
  alias is declared by the client) AND the request is bridged. turnpike executes the searches
  itself in a bounded loop (`0..=max_loops`, default 10, tightened one-way by the tool's
  `max_uses`), appends `role:"tool"` results, relaxes a
  **forced** `tool_choice` (`"required"`, or a pin to `web_search`) to `"auto"` **before** the loop
  via `relax_forced_tool_choice()`, sums usage, and prefixes the final answer with
  `server_tool_use` + `web_search_tool_result` trace blocks. The relaxation is pre-loop, not
  post-iteration-0, because reasoning-mode upstreams reject a forced choice outright
  (`400 … Thinking mode does not support this tool_choice`): relaxing only from iteration 1 left
  iteration 0 to forward the client's pin, and the upstream's 400 went straight back to the client
  with no search executed. `"auto"`/`"none"` and a pin to any *other* tool pass through untouched.
  With no search provider configured,
  server tools are stripped from bridged requests. A non-streaming client gets the buffered loop
  (iterations non-streaming upstream, assembled JSON back); a streaming client gets the **live**
  loop, where every iteration is streamed from the upstream and forwarded as it arrives —
  `web_search` calls open `server_tool_use` blocks as the model produces them, the searches run at
  that iteration's `finish_reason`, `web_search_tool_result` is emitted, and the loop re-invokes on
  the same SSE stream. That is Anthropic's own server-tool streaming grammar, and it is what makes
  the rendition incremental (`anthropic_json_to_sse`, which synthesized the whole message and
  re-emitted it, is gone). Thinking blocks are emitted only when the request asked for them;
  `stop_sequences` are matched locally rather than forwarded as OpenAI's `stop`, because OpenAI
  strips the sequence from the text it returns and a hit would otherwise be unrecoverable. Every executed search's tool-result content
  is wrapped in an explicit `untrusted web data` trust boundary by `format_results()` (the single
  choke point for Exa and SearXNG in `src/search/mod.rs`) — web content can carry prompt injection.
- **Model resolution** (`Config::resolve()`): exact route id → route whose upstream model matches
  (ids containing `/` or `:` resolve here, before the provider split) → `provider/model` or
  `provider:model`. **`resolve()` stays pure** — `&self`, no I/O, no state — and always answers
  the primary (the first *enabled* target). "Which target serves *this* request, right now?" is stateful and request-scoped, so it
  lives on `Gateway` (`select_index_at`); folding the two would make the launcher and `/v1/models`
  advance round-robin counters, and "what does this name mean" would stop being deterministic.
- **Per-route targets, array-only** (`docs/routing.md`): **every model is a
  `[[routes.<id>.target]]` block** and a chain index **is** the `target` array index — target 0
  included. There is no route-level `provider`/`model` in the schema; a legacy flat
  pair still *parses* through a private `RouteCfgRaw` + `#[serde(try_from)]` layer that turns it
  into target 0, and `turnpike serve` **migrates the file** at startup (`migrate_config_file`,
  comment-preserving via `toml_edit`, `<config>.bak` backup, warning and continuing in memory if
  the write fails). Writers normalize too (`setup::run_with`, `config-edit --load`/`save`), so
  nothing new emits the old shape. `RouteCfg::targets()` is the document truth the editor reads;
  `RouteCfg::enabled_targets()` is the single definition of "what can serve this route", read by
  resolution, selection, the catalog detail, and `doctor`. Rule 2 of resolution scans the
  **enabled targets**, or a request for a target's upstream id would silently stop resolving. Round-robin counters are keyed by **route id, not index** (`routes` is
  a `BTreeMap`, so iteration is alphabetical) and built **once** in `Gateway::new` — a
  per-request map degenerates to "always target 0". `strategy` is one of `static` (default),
  `load-balance` (round-robin), `failover` (in order), `peak-hours`. **Peak hours** are per-target
  UTC windows (`peak_hours = ["01:00-04:00", "06:00-10:00"]`, half-open, wrapping past midnight
  when `end < start`). **`peak_days`** restricts a target's windows to selected weekdays
  (`["mon", …]`; omitted = every day, `[]` = never) — part of the peak-hours config, per target.
  Peak awareness is a **route-level modifier**: `respect_peak_hours = true`
  (or the older `peak-hours` strategy, which implies it) makes `peak_order()` put outside-window
  targets first, `select_index_at` read that order for every strategy, `serving_pool()` restrict
  `load-balance` to the cheap ones, and `select_affinity` re-pin a target that enters a window.
  The clock (UTC weekday + minute) is read **once per request** (never per attempt) and threaded
  as `PeakClock`; the weekday is the instant's, so a wrapping window's tail follows the new day.
  **`enabled = false`** takes a target out of service without deleting the block: resolution,
  `select_index_at`, `peak_pick`, the round-robin count and `effective_context_tokens` all walk
  `RouteCfg::enabled_targets()`, never `targets()`, and `resolve_route` answers
  `ResolveError::NoEnabledTarget` (mapped to `503`) when a route has none. `primary()` and
  `has_multiple_targets()` are the first/≥2 *enabled* entries. Doctor's `routes-no-enabled-target`
  warns; `validate` still checks every target, disabled ones included, so a dangling provider
  reference cannot hide until re-enable. The
  wizard's target UI and the desktop Routes panel treat the chain uniformly: Add / Edit / Move
  up / Move down / Peak hours / Enable/disable / Remove / Strategy, every op taking the array
  index; the route edit menu also toggles `cache_affinity` and `respect_peak_hours`. They refuse a
  non-`static` strategy on a 1-target route (the state `routes-strategy` lints) and reset a
  stranded strategy to `static` when a removal leaves one target. `cache_affinity = true` opts a
  `load-balance` route into **sticky per-conversation selection** — a SHA-256 pin over the
  replay-stable head `(model, system, messages[0])`, next-cursor pick on a miss, ~5-min TTL, and a
  fallback-served turn re-points the pin; plain `load-balance` keeps its documented single attempt
  (see docs/routing.md).
- **Failover is pre-first-byte only.** Once the first SSE byte reaches the client the response is
  committed; buffering to allow mid-stream failover would cost streaming latency on every request
  to such a route. Failover covers the **first upstream contact** only — `bridge()` re-sends the
  same target each loop iteration, so a mid-loop failure stays a hard error. It covers *fails*, not
  *is slow* (no first-byte timeout).
- **Retryable = a property of the target, not the request.** One predicate, `is_retryable`:
  transport errors, `429`, and `5xx` retry; `400`/`422` never do, because retrying the request class
  multiplies latency and returns the same error. `classify()` must call it on the **raw**
  `reqwest::Response`, before anything converts a non-2xx into a client error, or 5xx failover
  silently no-ops while a `429`-only test still passes. A `401` therefore does **not** fail over
  today (the allowlist is deferred) — `doctor`'s `key-resolvable` is how a dead primary key still
  gets noticed. When every target fails, the client gets the **first** target's error.
- **Context window** (`effective_context_tokens()`): the route's own `context_tokens`, if set, wins
  outright (the explicit static override); `static` routes advertise exactly that field, unchanged;
  an active strategy takes `min()` over the targets that declare one, falling back to the route
  field when none do.
- **Key precedence is env > store > inline**, implemented once as the *pure* `secrets::resolve_chain`
  (no env reads, no I/O — that is what makes it testable without mutating the environment). An
  unreadable store never errors a lookup; it degrades to env/inline with a warning, because a
  gateway that refuses to start over a secrets file is worse than one that starts without it.
  `serve`/`launch`/`routes` degrade; `setup`/`doctor` fail hard.
- **stdout is program output; stderr is diagnostics.** Prompts go through `setup::prompt` only,
  everything else through `tracing`. A prompt sharing a descriptor with an `INFO` is how a wizard
  becomes unusable under `RUST_LOG=debug`.
- **The config view is the redaction boundary** (`src/view.rs`): `turnpike config` reports key
  *tiers* (`env VAR` / `store` / `inline (plaintext)` / `missing` / `not required`), never values,
  and `extra_headers` by **name only**. `config.rs` derives **only `Deserialize`** on purpose —
  `ProviderCfg.api_key` and `SearchCfg.api_key` are plaintext with no `serde(skip)`, so adding
  `Serialize` to those types to feed a UI would leak every inline key. `Secret::expose()` must
  never be called from any view path; the view reads only the source. The desktop shell consumes
  this view, so this is also what keeps credentials out of the webview.
- **`Fail` vs `Warn` in `doctor`**: `Fail` means the gateway cannot serve the config at all — the
  two `config::validate` rules (no providers; a target naming an unknown provider) and nothing
  more. Everything else is a lint → `Warn`. Do not widen `validate` to cover a lint; it breaks
  working configs.
- **The desktop bundle carries the CLI, and that payload is a build input**
  (`desktop/src-tauri/src/cli_install.rs`): `binaries/turnpike-cli` is declared as a
  `bundle.resources` entry, and `tauri-build` validates it at build-script time on **every** target — so
  a fresh clone cannot `cargo check`/`test`/`clippy` the desktop crate until it is staged
  (`npm run stage-cli`; `release.yml` gets it from `download-artifact`). It is an install *source*,
  never a run candidate: `resolve` keeps the order `$TURNPIKE_BIN` → dev target → install dirs →
  `$PATH`, and the payload is copied out only on an explicit install — and then only on **Windows**,
  where `install()` copies it; macOS `install()` shells out to `curl` for the release tarball instead,
  because installing a copy the app wrote itself is what produced a binary the code-signing monitor
  SIGKILLed at dyld load (`CODESIGNING` / `Invalid Page`). The payload is therefore still shipped and
  still a build input on both platforms, but on macOS it is not the file the install path reads.
  That is what closes the desktop-only dead end — without it, a bundle on a machine with no CLI has
  no in-app way forward.
- **One release pipeline, and the desktop half sits downstream of the CLI half**
  (`.github/workflows/release.yml`): `cli-macos`/`cli-windows` → `cli-sums`, and each desktop job
  `needs:` **its own platform's CLI job** (not `cli-sums`) to consume the binary it bundles. The CLI
  jobs upload their artifacts before any Tauri build starts, so a slow or broken desktop job cannot
  cost the CLI its assets. The workflow does **not** create the GitHub Release — the maintainer
  publishes it, firing `release: published`, and every job attaches with `gh release upload
  --clobber`. Desktop assets carry the `turnpike_desktop-` prefix so the `turnpike-*` checksum glob
  cannot match them. `desktop-sums` also assembles `latest.json` — the manifest the updater polls —
  from the `.sig` files `createUpdaterArtifacts` emits, gated on **both** platforms' signatures being
  present: Tauri validates the whole manifest before it compares versions, so a one-platform manifest
  would disable updates on both. One version spans the whole repo, with a CI drift check over the
  six places it is written: both `Cargo.toml`s and both `Cargo.lock`s (name-anchored, so a
  dependency that happens to carry the same number cannot answer for ours), `package.json` and
  `package-lock.json`. `tauri.conf.json` must **not** pin one — Tauri derives it from the crate.

## Documentation

`docs/` is the design source of truth: architecture, HTTP surface, bridge translation tables +
streaming grammar, search middleware, configuration, launchers, and the Anthropic API surface as an
outside client sees it (`anthropic-compat.md`, with its probe in `tests/anthropic_compat_check.py`).
The repo's own rule:
**"The code is the source of truth — if a doc and the code disagree, the doc is wrong."**
So when behavior changes, update the relevant `docs/*.md` too.

## Config conventions

- Location: `--config`, else `$TURNPIKE_CONFIG`, else `~/.config/turnpike/config.toml`.
- The `config.toml` at the repo root is **gitignored local state** — it maps active routes to
  upstream providers and references API-key env vars (`OPENCODE_API_KEY`, `EXA_API_KEY`); keys
  themselves never go in the repo. `config.example.toml` is the committed sample.
- **Keys have three homes, in precedence order: env var → encrypted store → inline `api_key`.**
  The store lives at `~/.turnpike/` (`$TURNPIKE_HOME` overrides it — that is the test hook, never
  mutate `HOME` in tests): a 0600 `master.key` and a 0600 `secrets.toml` of AES-256-GCM records,
  one namespace per canonicalized config path. `turnpike setup` writes them; `turnpike doctor`
  audits them. Layout, crypto and the failure modes are in `docs/secrets.md`.
- **Encryption at rest is not a privilege boundary** and must not be described as one. It protects
  the *ciphertext* — `secrets.toml` is safe to back up, sync or paste — not the plaintext against
  another process running as the same user, which can read `master.key` just as easily as it could
  read a plaintext key file.
- Secrets are resolved **once at startup** by `secrets::hydrate`, into `#[serde(skip)]` fields on
  `ProviderCfg`/`SearchCfg`. `Config::resolve()` clones the provider config, so they ride along to
  the proxy and `Gateway::new`/`SearchManager::from_config` need no knowledge of the store.
- OpenCode notes: `zen` is Anthropic-spec (`opencode.ai/zen`); `zen-go` is OpenAI-spec
  (`opencode.ai/zen/go`) and needs the extra header `x-opencode-session`. Routing a client to
  `zen-go` means the request is bridged (chat-completions upstream, translated back).

## Testing conventions

- Inline `#[cfg(test)] mod tests` per file — unit tests exercise translation, stream grammar,
  config resolution, and launcher env/profile shape. The one exception is `tests/config_edit_stdout.rs`:
  a process-boundary property (spawned binary, its stdout is one JSON line) that an inline test
  cannot assert, because every test in the binary shares one stdout and a capture there races
  the suite. The second is `tests/anthropic_compat_check.py`: a live-network probe of a *running*
  gateway (findings in `docs/anthropic-compat.md`), which needs a real provider key behind it and
  spends upstream quota, so it cannot be a `cargo test`. `--local-only` runs the subset that never
  reaches the upstream. It reports `KNOWN` for each divergence that doc records, so a `FAIL` always
  means something new.
- **No env mutation in tests.** `TURNPIKE_HOME` points at `temp_root(tag)` instead of mutating
  `HOME`; `resolve_chain` is pure for the same reason.
- Mock injection **by construction**, not by global: `MemoryStore` for the secret store,
  `ScriptedPrompt` for the wizard (which takes `&mut dyn Prompter`), `SearchManager::new` for the
  search middleware.
- Router-level tests use axum `tower::ServiceExt::oneshot` against a stub upstream bound to
  `127.0.0.1:0` under tokio. A mock `SearchProvider` is injected via `SearchManager::new` for
  the search middleware loop test.
- Everything is an async-trait + reqwest-anywhere; no test fixtures on disk — with the same
  exception: `tests/config_edit_stdout.rs` writes a scratch config and store under a temp dir
  (never `~/.turnpike`, so no env mutation).

## Not implemented by design

- OpenAI-family client → Anthropic-spec provider (reverse bridge) → HTTP 400.
- Request-body rewriting beyond the `model` field on passthrough (the Auto mode review's
  conditional response stamp is the one exception) and the full translation on bridge.
- Anything that listens outside loopback.