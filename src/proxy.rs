//! The gateway server: a passthrough reverse proxy with model remapping.
//!
//! Mirrors Ollama's Claude Desktop gateway design:
//! - loopback-only listener, browser-origin rejection, upstream credential
//!   injection (the client's placeholder key is never forwarded),
//! - `/v1/messages` and OpenAI paths are forwarded byte-for-byte except for
//!   the rewritten `model` field,
//! - responses stream straight back (no buffering), like Ollama's
//!   `FlushInterval: -1`,
//! - unknown paths are 404; `/_health` identifies the gateway.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::config::{family_for_path, Config, Family, ResolveError};

const MAX_BODY_BYTES: usize = 64 << 20;
const HEALTH_PATH: &str = "/_health";
const HEALTH_HEADER_NAME: &str = "x-turnpike-gateway";

pub struct Gateway {
    pub config: Arc<Config>,
    pub http: reqwest::Client,
    /// Agentic middleware: server-side execution of built-in tools. `None`
    /// when no search provider is configured.
    pub search: Option<Arc<crate::search::SearchManager>>,
    /// Middleware loop budget (from `[search] max_loops`).
    pub search_max_loops: usize,
    /// Agentic middleware: turnpike answers Claude's Auto mode review itself
    /// (`[safeguards]`) — for bridged routes, and for passthrough turns whose
    /// provider returned no verdicts of its own. `None` when no review route is
    /// configured — requests then behave exactly as before the feature existed.
    pub safeguards: Option<SafeguardsReviewer>,
    /// Round-robin cursors for `load-balance` routes, one entry per route id.
    ///
    /// Keyed by route id rather than by index because `routes` is a
    /// `BTreeMap`: iteration is alphabetical, not declaration order, so an
    /// index-keyed cursor would silently reshuffle when a route is renamed or
    /// added. Built once in [`Gateway::new`] and only ever incremented — a
    /// per-request map would reset every cursor to 0 and degenerate
    /// round-robin into "always target 0", a bug that passes a single-request
    /// test and fails the moment anything is concurrent.
    round_robin: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// Conversation-affinity pins for the `load-balance` routes that opted in
    /// (`cache_affinity = true`): route id → head-key → pinned target.
    ///
    /// Prompt-cache state lives on the (provider, model) pair a target points
    /// at, so plain rotation re-bills one conversation's whole history at full
    /// price on every turn and writes duplicate caches on both sides. The pin
    /// keeps a conversation on the target that already holds its cache; a key
    /// nobody has seen takes the next round-robin slot, so distinct
    /// conversations still spread. In-memory on purpose: a restart re-rolls
    /// each conversation once, then re-sticks, which is the same one-turn cost
    /// the provider's cold cache would charge anyway.
    affinity: std::sync::Mutex<
        std::collections::HashMap<String, std::collections::HashMap<[u8; 32], Affinity>>,
    >,
}

/// How long a pinned target stays valid — about Anthropic's prompt-cache
/// lifetime. A stick that outlives a warm cache is worthless twice over: it
/// keeps steering a conversation at a provider that would charge full price,
/// long after the miss it was avoiding stopped being avoidable.
const AFFINITY_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// One conversation's pin: which chain position serves it (refreshed on every
/// hit, re-pointed when a fallback had to serve the turn), and when it was
/// last used — the TTL's clock.
struct Affinity {
    index: usize,
    last_seen: std::time::Instant,
}

/// The UTC clock a peak selection is evaluated against: the weekday and the
/// minute of the day. Read once per request and threaded by value, so one
/// request cannot straddle a minute or midnight boundary mid-selection.
#[derive(Debug, Clone, Copy)]
struct PeakClock {
    weekday: crate::config::Weekday,
    minute: u32,
}

impl PeakClock {
    /// A clock at `minute` on Monday — for tests that exercise only the time of
    /// day (their targets default to every weekday).
    #[cfg(test)]
    fn at(minute: u32) -> Self {
        Self {
            weekday: crate::config::Weekday::Mon,
            minute,
        }
    }
}

/// The current UTC clock — what `peak-hours` schedules are written against.
/// Unix time carries no leap seconds and no local timezone, which is exactly
/// the stability a published pricing window needs. A clock reading before the
/// epoch (a broken system clock) counts as the Unix epoch.
fn utc_peak_clock() -> PeakClock {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    PeakClock {
        weekday: crate::config::Weekday::from_days_since_epoch(secs / 86_400),
        minute: ((secs % 86_400) / 60) as u32,
    }
}

/// Whether this target is inside one of its pricey windows **today** — the
/// window must cover the minute, and today's weekday must be one the target
/// lists. A day not listed means no peak pricing, so the target reads as free.
fn in_peak(t: &crate::config::Resolved, clock: PeakClock) -> bool {
    t.peak_days.contains(&clock.weekday) && t.peak_hours.iter().any(|w| w.contains(clock.minute))
}

/// The enabled targets outside their own windows, in chain order.
fn free_indices(targets: &[crate::config::Resolved], clock: PeakClock) -> Vec<usize> {
    targets
        .iter()
        .enumerate()
        .filter(|(_, t)| !in_peak(t, clock))
        .map(|(i, _)| i)
        .collect()
}

/// Free targets first, then the in-peak ones, each in chain order.
///
/// The order is what "peak awareness" means for every strategy that walks a
/// chain: a cheap target is always tried before a pricey one, and the pricey
/// ones stay in the tail as a last resort (a target in its peak window beats no
/// answer at all).
fn peak_order(targets: &[crate::config::Resolved], clock: PeakClock) -> Vec<usize> {
    let free = free_indices(targets, clock);
    let mut order = free.clone();
    order.extend((0..targets.len()).filter(|i| !free.contains(i)));
    order
}

/// What `load-balance` rotates over under peak awareness: the free targets
/// when there are any, else every target — price never refuses a request.
fn serving_pool(res: &crate::config::RouteResolution, clock: PeakClock) -> Vec<usize> {
    if !res.peak_aware {
        return (0..res.targets.len()).collect();
    }
    let free = free_indices(&res.targets, clock);
    if free.is_empty() {
        (0..res.targets.len()).collect()
    } else {
        free
    }
}

/// The `peak-hours` head: the first target that is not inside one of its own
/// windows. When every target is in peak the first target serves — a request
/// is never refused over price, and the choice stays deterministic. Pure, so
/// the boundaries are testable without a clock.
fn peak_pick(targets: &[crate::config::Resolved], clock: PeakClock) -> usize {
    peak_order(targets, clock).first().copied().unwrap_or(0)
}

/// The attempt chain for a selection that moves one target to the front: that
/// target first, then the rest of the peak-aware order. Used by `cache_affinity`
/// (its pin leads) so the retry walk still prefers cheap targets.
fn chain_from_head<'a>(
    order: &[usize],
    targets: &'a [crate::config::Resolved],
    head: usize,
) -> Vec<(usize, &'a crate::config::Resolved)> {
    let mut chain = Vec::with_capacity(order.len());
    chain.push((head, &targets[head]));
    chain.extend(
        order
            .iter()
            .copied()
            .filter(|i| *i != head)
            .map(|i| (i, &targets[i])),
    );
    chain
}

impl Gateway {
    pub fn new(config: Arc<Config>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            // No overall timeout: streams can be long-lived.
            .build()
            .expect("reqwest client");
        let search = crate::search::SearchManager::from_config(&config.search).map(Arc::new);
        if search.as_ref().map(|s| s.is_available()).unwrap_or(false) {
            tracing::info!(
                provider = %config.search.provider,
                max_loops = config.search.max_loops,
                "agentic search middleware enabled"
            );
        }
        let safeguards =
            config
                .safeguards
                .review_route
                .clone()
                .map(|route_id| SafeguardsReviewer {
                    timeout: std::time::Duration::from_secs(config.safeguards.timeout_secs.max(1)),
                    route_id,
                });
        if let Some(r) = &safeguards {
            tracing::info!(
                review_route = %r.route_id,
                timeout_secs = config.safeguards.timeout_secs,
                "safeguards review middleware enabled"
            );
        }
        Self {
            search_max_loops: config.search.max_loops.max(1),
            round_robin: std::sync::Mutex::new(std::collections::HashMap::new()),
            affinity: std::sync::Mutex::new(std::collections::HashMap::new()),
            config,
            http,
            search,
            safeguards,
        }
    }

    /// Which chain index serves this request.
    ///
    /// The only stateful half of routing, and the only reason this lives on
    /// `Gateway` rather than in `Config::resolve_route` — see that method's
    /// doc comment for why the two are separate. `static` and `failover` take
    /// the head (for `failover` the *ordering of attempts* is the policy, so
    /// choosing among them is not a decision); `load-balance` advances a
    /// per-route cursor.
    ///
    /// Peak awareness is a modifier, not a strategy: a route sets it with
    /// `respect_peak_hours = true` (any strategy), and `strategy = "peak-hours"`
    /// is the older spelling of the same thing. When it is on, selection reads
    /// the chain cheap-first — `static` and `failover` take the first target
    /// outside its windows, and `load-balance` rotates among the cheap ones,
    /// touching an in-peak target only when every target is in peak.
    ///
    /// The clock is a parameter so one request reads it once: a per-attempt
    /// read could flip at a minute or midnight boundary and make the request's
    /// own chain non-deterministic.
    fn select_index_at(&self, res: &crate::config::RouteResolution, clock: PeakClock) -> usize {
        use crate::config::Strategy;
        let head = || {
            if res.peak_aware {
                peak_pick(&res.targets, clock)
            } else {
                0
            }
        };
        let index = match res.strategy {
            Strategy::Static | Strategy::Failover | Strategy::PeakHours => head(),
            Strategy::LoadBalance => {
                let pool = serving_pool(res, clock);
                if pool.len() < 2 {
                    pool.first().copied().unwrap_or(0)
                } else {
                    pool[self.advance_cursor(&res.route_id, pool.len())]
                }
            }
        };
        if res.peak_aware {
            tracing::debug!(
                route = %res.route_id,
                minute = clock.minute,
                weekday = %clock.weekday,
                index,
                in_peak = res.targets.iter().filter(|t| in_peak(t, clock)).count(),
                "peak-hours: target selected"
            );
        }
        index
    }

    /// The one round-robin advance — `load-balance` and the affinity miss
    /// path draw from the same cursor, so a policy change here cannot leave
    /// one caller picking from a distribution the other never sees.
    fn advance_cursor(&self, route_id: &str, total: usize) -> usize {
        let mut cursors = self.round_robin.lock().unwrap();
        let cur = cursors.entry(route_id.to_string()).or_insert(0);
        let slot = *cur % total;
        *cur = cur.wrapping_add(1);
        slot
    }

    /// The sticky half of cache-aware selection for the `load-balance` routes
    /// that opted in (`cache_affinity = true`): a conversation — identified by
    /// its head key — keeps serving from the target it was first assigned to.
    ///
    /// The design carries measured evidence, kept in one home —
    /// docs/routing.md's "Cache affinity" section — so a re-measurement
    /// updates a single place.
    ///
    /// - **The cursor advances on a miss only.** Distinct conversations keep
    ///   taking turns of the round-robin, so load still spreads; a pinned
    ///   conversation never touches the counter again.
    /// - **Entries expire at ~Anthropic's cache TTL.** A pin that outlives a
    ///   warm cache steers at a provider that charges full price. Expiry prunes
    ///   on the miss that notices it — hits must stay cheap.
    ///
    /// Nested-lock order is fixed here: `affinity` before `round_robin`;
    /// `select_index_at` takes the latter alone.
    fn select_affinity(
        &self,
        res: &crate::config::RouteResolution,
        key: [u8; 32],
        pool: &[usize],
    ) -> usize {
        let now = std::time::Instant::now();
        let total = pool.len();
        let mut pins = self.affinity.lock().unwrap();
        // The hit path answers straight off a borrow — no route-id clone, no
        // insert machinery; the `entry()` walk below only runs on a miss.
        if let Some(pin) = pins
            .get_mut(&res.route_id)
            .and_then(|per| per.get_mut(&key))
        {
            // A pin only answers while its target is still in the pool. Under
            // peak awareness the pinned pair may have entered a pricey window,
            // and steering the conversation back to it would defeat the
            // schedule — such a pin is a miss, re-rolled from the cheap side.
            if now.duration_since(pin.last_seen) < AFFINITY_TTL && pool.contains(&pin.index) {
                pin.last_seen = now;
                tracing::debug!(
                    route = %res.route_id,
                    key = %short_hex(&key),
                    index = pin.index,
                    "affinity: sticky hit"
                );
                return pin.index;
            }
            // The TTL ran out, the pin left the pool, or the config shrank
            // under it: the refill below replaces the dead entry.
        }
        let per_route = pins.entry(res.route_id.clone()).or_default();
        per_route.remove(&key);
        let slot = self.advance_cursor(&res.route_id, total);
        let index = pool.get(slot).copied().unwrap_or(0);
        per_route.retain(|_, p| now.duration_since(p.last_seen) < AFFINITY_TTL);
        per_route.insert(
            key,
            Affinity {
                index,
                last_seen: now,
            },
        );
        tracing::debug!(
            route = %res.route_id,
            key = %short_hex(&key),
            index,
            "affinity: new pin"
        );
        index
    }

    /// Point a conversation's pin at the target that served it when a
    /// *fallback* had to: that target now holds a fresh copy of the prompt,
    /// so the conversation's cache moved with it. The sticky path never
    /// calls this — [`Gateway::select_affinity`] already refreshed the pin's
    /// clock on the hit — and a turn where *no* target answered never does
    /// either: the next turn retries the sticky pick first, exactly as
    /// `failover` would.
    fn repoint_affinity(&self, res: &crate::config::RouteResolution, key: [u8; 32], index: usize) {
        let mut pins = self.affinity.lock().unwrap();
        pins.entry(res.route_id.clone()).or_default().insert(
            key,
            Affinity {
                index,
                last_seen: std::time::Instant::now(),
            },
        );
        tracing::debug!(
            route = %res.route_id,
            key = %short_hex(&key),
            index,
            "affinity: re-pointed"
        );
    }
}

pub fn router(gw: Arc<Gateway>) -> Router {
    Router::new()
        .route(HEALTH_PATH, get(health))
        .route("/v1/models", get(models))
        .route("/v1/models/{id}", get(model_by_id))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/messages", post(forward_anthropic))
        .route("/v1/messages/batches", post(batches_unimplemented))
        .route("/v1/chat/completions", post(forward_chat_completions))
        .route("/v1/completions", post(forward_completions))
        .route("/v1/responses", post(forward_responses))
        .route("/v1/embeddings", post(forward_embeddings))
        .with_state(gw)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health() -> Response {
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(
        HeaderName::from_static(HEALTH_HEADER_NAME),
        HeaderValue::from_static("1"),
    );
    res
}

/// Anthropic-style model catalog built from the configured routes, in the
/// shape Claude Desktop's third-party inference expects.
async fn models(State(gw): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if let Some(res) = guard(&headers) {
        return res;
    }
    let search = gw.search.is_some();
    // A route whose every target is disabled cannot serve, so it is not in the
    // catalog: advertising it would hand a client an id that answers 503.
    let data: Vec<Value> = gw
        .config
        .routes
        .iter()
        .filter(|(_, route)| route.enabled_targets().next().is_some())
        .map(|(id, route)| model_entry(id, route, search))
        .collect();
    let first = data.first().and_then(|m| m.get("id")).cloned();
    let last = data.last().and_then(|m| m.get("id")).cloned();
    Json(json!({
        "data": data,
        "first_id": first,
        "last_id": last,
        "has_more": false,
    }))
    .into_response()
}

/// Retrieve one model by id. Anthropic returns the bare `ModelInfo` object
/// here — not the list envelope `models()` builds.
async fn model_by_id(
    State(gw): State<Arc<Gateway>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(res) = guard(&headers) {
        return res;
    }
    match gw.config.routes.get(&id) {
        // The catalog omits a route with no enabled target; retrieve must
        // agree, or one endpoint would describe a model the other does not have.
        Some(route) if route.enabled_targets().next().is_some() => {
            Json(model_entry(&id, route, gw.search.is_some())).into_response()
        }
        _ => anthropic_error(StatusCode::NOT_FOUND, format!("model {id:?} not found")),
    }
}

/// The Message Batches API is unimplemented, and this says so.
///
/// The path used to map to the Messages handler, so a well-formed batch
/// envelope (`{"requests": […]}`) was decoded as a Messages body and refused
/// with a confusing `400 "model is required"`. A shaped 404 states what is
/// actually true — this endpoint is not served here — and reaches the client
/// as a coherent Anthropic error rather than a parse failure.
async fn batches_unimplemented(headers: HeaderMap) -> Response {
    if let Some(res) = guard(&headers) {
        return res;
    }
    anthropic_error(
        StatusCode::NOT_FOUND,
        "the Message Batches API is not implemented by turnpike",
    )
}

/// One `/v1/models` entry.
///
/// Shared by the catalog and retrieve-by-id so the two cannot describe the same
/// route differently. `search_configured` is what makes
/// `capabilities.server_tools` honest: it is the middleware's real
/// availability, not a claim about what the upstream model could do.
fn model_entry(id: &str, route: &crate::config::RouteCfg, search_configured: bool) -> Value {
    // A strategy route serves several upstream models behind one id; name
    // them in `detail` so the catalog is honest about what it will route to,
    // without inventing synthetic per-target ids (which would change what
    // Claude Desktop's picker lists).
    // The catalog describes what can *serve*, so disabled targets are left out
    // of the detail line as well as out of the chain.
    let targets: Vec<&crate::config::TargetCfg> = route.enabled_targets().collect();
    let detail = if targets.len() > 1 {
        let models: Vec<&str> = targets.iter().map(|t| t.model.as_str()).collect();
        models.join(", ")
    } else {
        route.primary().model.clone()
    };
    // Anthropic's spec: "Keys are always present for all known capabilities",
    // so the shape is the contract even where the answer is "no". Every value
    // below describes what *turnpike* does, not what the upstream could do.
    let cap = capability;
    json!({
        "type": "model",
        "id": id,
        "display_name": route.display_name.clone().unwrap_or_else(|| route.primary().model.clone()),
        "created_at": route.created_at.clone().unwrap_or_else(|| "2025-01-01T00:00:00Z".into()),
        "max_tokens": route.max_tokens.unwrap_or(64_000),
        // The context window, from config. `null` when the route declares
        // none — never `max_tokens`, which is the *output* cap.
        "max_input_tokens": crate::config::effective_context_tokens(route),
        "capabilities": {
            "batch": cap(false),
            "citations": cap(false),
            "code_execution": cap(false),
            "context_management": {
                "supported": false,
                "clear_thinking_20251015": Value::Null,
                "clear_tool_uses_20250919": Value::Null,
                "compact_20260112": Value::Null,
            },
            "effort": {
                "supported": false,
                "low": cap(false),
                "medium": cap(false),
                "high": cap(false),
                "max": cap(false),
                "xhigh": Value::Null,
            },
            // image_to_url() bridges both base64 and url image blocks.
            "image_input": cap(true),
            "pdf_input": cap(false),
            "server_tools": {
                "supported": search_configured,
                "web_search": cap(search_configured),
                "code_execution": cap(false),
            },
            "structured_outputs": cap(false),
            "thinking": {
                "supported": true,
                "types": {
                    "enabled": cap(true),
                    "disabled": cap(true),
                    "adaptive": cap(false),
                },
            },
        },
        "line": anthropic_line(route),
        "anthropic_family_tier": route.family,
        "is_family_default": true,
        "detail": detail,
    })
}

fn capability(supported: bool) -> Value {
    json!({ "supported": supported })
}

/// The route's `family` as Anthropic's `line`, or `null`.
///
/// Anthropic warns "do not infer a line from the `id`", and this does not: it
/// reports the tier the route *declares*, and only when it is one of the lines
/// Anthropic defines.
fn anthropic_line(route: &crate::config::RouteCfg) -> Value {
    const LINES: &[&str] = &["haiku", "sonnet", "opus", "fable", "mythos"];
    match route.family.as_deref() {
        Some(f) if LINES.contains(&f) => json!(f),
        _ => Value::Null,
    }
}

/// Whether a failed attempt against one target should fall over to the next.
///
/// v1 is **429, any 5xx, and transport errors**. The distinction being drawn
/// is between a failure that is a property of the *target* — this provider is
/// busy, this provider is down, this host is unreachable — and one that is a
/// property of the *request*, which every target would fail identically.
/// `400` and `422` are the request class and never retry: a bad request against
/// a three-target route would cost three round-trips to return the same error.
///
/// The broader "this target is misconfigured" class (401/402/403/404/408) is a
/// deliberate later decision rather than an oversight: adding it changes what
/// a failover chain *means*. Today `failover` says "my provider is busy, use
/// another"; adding 401 makes it say "my provider is misconfigured, quietly
/// use another" — which is how a rotated key never gets noticed. `doctor`'s
/// `key-resolvable` check is the honest place to catch that class.
///
/// Keeping the trigger set in one predicate is the point: widening it later is
/// one function, not a refactor.
fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// One attempt's outcome, before it is either committed to the client or
/// retried against the next target.
enum Attempt {
    /// The attempt produced the client's response. For a spec match this is
    /// the raw upstream response, still holding its body; for a bridged target
    /// it is the already-converted `Response` — `bridge` owns its rendition
    /// and classifies its own statuses, as the one place that sees its own
    /// first-contact boundary.
    Responded(Response),
    /// The attempt failed and the status, when there was one, is retryable.
    /// Carries the client-facing error so the *first* target's message can be
    /// returned if every target fails.
    Retry(Response),
    /// The attempt failed in a way no other target would help with. Returned
    /// to the client as-is.
    Fatal(Response),
}

/// Classify one response, calling `is_retryable` on the *raw* response.
///
/// This has to happen before anything converts a non-2xx into a client error:
/// `upstream_error_response` returns an already-built `Response`, whose status
/// has been remapped and whose body has been consumed, so a check made after
/// it would see every failure as alike and 5xx failover would silently become
/// a no-op.
async fn classify(upstream: reqwest::Response, provider: &str) -> Attempt {
    let status = upstream.status();
    if status.is_success() || !is_retryable(status) {
        return Attempt::Responded(turnpike_response(upstream).await);
    }
    Attempt::Retry(spec_error_of(status, provider, upstream).await)
}

/// The transport-failure response, built once: a 502 that `is_retryable`
/// classifies retryable, naming the provider. Passthrough
/// ([`transport_attempt`]) and bridged ([`send_openai_chat`],
/// [`single_shot_bridge`]) both spell their transport failure through this
/// one builder, so the message and the class cannot drift between spec paths.
fn transport_error<E: std::fmt::Display>(e: E, provider: &str) -> Response {
    anthropic_error(
        StatusCode::BAD_GATEWAY,
        format!("upstream {provider} unavailable: {e}"),
    )
}

/// A transport failure — refused, DNS, TLS, connect timeout — provably never
/// reached the model, so a retry costs nothing and is the safest case there is.
fn transport_attempt<E: std::fmt::Display>(e: E, provider: &str) -> Attempt {
    tracing::warn!(error = %e, provider, "upstream unreachable; trying the next target");
    Attempt::Retry(transport_error(e, provider))
}

/// Read a retryable upstream failure into a client-facing error, keeping the
/// upstream's own message.
///
/// A retryable response is never sent to the client — it is either superseded
/// by a later target's answer or, if every target fails, this is the message
/// that gets returned. So reading the body here costs nothing and is the only
/// read it gets. The extraction mirrors `upstream_error_response` so that a
/// passthrough route and a bridged one describe the same failure the same way;
/// without that, which message a user sees would depend on whether their
/// primary happens to be Anthropic-spec.
///
/// `provider` is only used to say *who* failed when the upstream says nothing
/// useful — the status alone does not identify the target in a failover chain.
async fn spec_error_of(
    status: StatusCode,
    provider: &str,
    upstream: reqwest::Response,
) -> Response {
    let text = upstream.text().await.unwrap_or_default();
    tracing::warn!(
        %status,
        provider,
        body = %text.chars().take(300).collect::<String>(),
        "upstream error"
    );
    let msg = crate::translate::error_to_anthropic(&text)
        .map(|(m, _)| m)
        .unwrap_or_else(|| {
            if text.is_empty() {
                format!("upstream {provider} returned {status}")
            } else {
                text.chars().take(500).collect()
            }
        });
    let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    anthropic_error(code, msg)
}

/// Local heuristic token estimate — no upstream call, mirroring Ollama's
/// gateway behavior for /v1/messages/count_tokens.
async fn count_tokens(State(gw): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(res) = guard(&headers) {
        return res;
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return anthropic_error(StatusCode::BAD_REQUEST, format!("decode request: {e}")),
    };
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Err(e) = gw.config.resolve(model) {
        // 404, matching `forward()`. The same unknown id must not be
        // `not_found_error` on /v1/messages and `invalid_request_error` here:
        // a client branching on the error type would read one name as missing
        // and the other as malformed.
        return resolve_error(StatusCode::NOT_FOUND, &e, Family::Anthropic);
    }
    Json(json!({ "input_tokens": estimate_tokens(&payload) })).into_response()
}

async fn forward_anthropic(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(gw, "/v1/messages", Family::Anthropic, headers, body).await
}

async fn forward_chat_completions(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(gw, "/v1/chat/completions", Family::OpenAI, headers, body).await
}

async fn forward_completions(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(gw, "/v1/completions", Family::OpenAI, headers, body).await
}

async fn forward_responses(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(gw, "/v1/responses", Family::OpenAI, headers, body).await
}

async fn forward_embeddings(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    forward(gw, "/v1/embeddings", Family::OpenAI, headers, body).await
}

// ---------------------------------------------------------------------------
// Conversation fingerprinting
// ---------------------------------------------------------------------------

/// A fingerprint term's canonical form, hashed from one serialization: the
/// `Value`'s own compact form, with its byte length returned alongside the
/// digest so the fingerprint log reports exactly the bytes hashed.
/// `preserve_order` keeps map keys in wire order, so the same payload always
/// serializes byte-identically (whitespace — which carries no tokens —
/// normalizes away; key order changes are a new identity, because the
/// replayed prompt would tokenize differently anyway).
fn term_digest(value: &Value) -> ([u8; 32], usize) {
    let ser = serde_json::to_string(value).expect("serde_json::Value serialization is infallible");
    (crate::secrets::sha256(ser.as_bytes()), ser.len())
}

/// The absent-system placeholder: hashing `null` distinguishes "no system
/// term" from a system that is literally the empty string, and a const item
/// gives the borrow a 'static home.
const NULL_SYSTEM: Value = Value::Null;

/// The replay-stable head of a conversation: `(system, anchor)`. Spec-aware:
/// an Anthropic body's `system` field is the system term and `messages[0]`
/// the anchor; for an OpenAI body a leading `role == "system"` message is the
/// system term and vacates itself from the anchor slot, so the two terms stay
/// disjoint. Borrowed, not cloned — the head can be 100+ KB of JSON, and
/// hashing only needs its serialization. `None` when there is no first
/// conversation message at all.
fn head_terms(payload: &Value) -> Option<(&Value, &Value)> {
    let msgs = payload.get("messages").and_then(Value::as_array)?;
    let (system, skip) = match payload.get("system").filter(|s| !s.is_null()) {
        Some(field) => (field, 0usize),
        None => match msgs.first() {
            Some(first) if first.get("role").and_then(Value::as_str) == Some("system") => {
                (first, 1usize)
            }
            _ => (&NULL_SYSTEM, 0usize),
        },
    };
    let anchor = msgs.get(skip)?;
    Some((system, anchor))
}

/// The conversation-affinity fingerprint, in one pass over the replay-stable
/// head: the digest over (model, system, first message) plus the serialized
/// sizes the debug fingerprint line reports, from the same bytes — the log
/// can never describe a head the key did not hash. Deliberately excludes
/// anything that grows per turn: a key that moves on turn 2 would re-import
/// the per-turn matching problem this head hash exists to avoid, and one
/// re-rolled stick costs a full-price re-read of the entire prompt. The
/// digest is the key [`Gateway::select_affinity`] pins by.
fn head_fingerprint(payload: &Value) -> Option<([u8; 32], usize, usize)> {
    let (system, anchor) = head_terms(payload)?;
    let (model_hash, _) = term_digest(payload.get("model").unwrap_or(&Value::Null));
    let (system_hash, system_len) = term_digest(system);
    let (anchor_hash, anchor_len) = term_digest(anchor);
    let mut joined = Vec::with_capacity(96);
    for part in [model_hash, system_hash, anchor_hash] {
        joined.extend_from_slice(&part);
    }
    Some((crate::secrets::sha256(&joined), system_len, anchor_len))
}

fn affinity_key(payload: &Value) -> Option<[u8; 32]> {
    head_fingerprint(payload).map(|(key, _, _)| key)
}

fn short_hex(bytes: &[u8]) -> String {
    crate::secrets::to_hex(&bytes[..8])
}

/// The per-request fingerprint at debug level: `head_key` plus the head's
/// sizes and the routed model, no bodies. Its live purpose is debugging a
/// pin — this is the key [`Gateway::select_affinity`] pins by, and a re-pin
/// is visible as the key changing between two lines.
fn log_fingerprint(payload: &Value) {
    let msgs = payload.get("messages").and_then(Value::as_array);
    // One pass: the key and the logged lengths come from the same
    // serializations.
    let fp = head_fingerprint(payload);
    let head = match &fp {
        Some((k, _, _)) => crate::secrets::to_hex(k),
        None => "none".into(),
    };
    let (system_len, anchor_len) = fp.map_or((0, 0), |(_, s, a)| (s, a));
    // Bound outside the macro: a type-relative path (`Value::as_str`) inside a
    // tracing field list resolves against tracing's own `field::Value` trait,
    // not serde_json's, and fails to compile.
    let model_name = payload.get("model").and_then(Value::as_str).unwrap_or("?");
    tracing::debug!(
        head_key = %head,
        n_msgs = msgs.map_or(0, |m| m.len()),
        system_len,
        anchor_len,
        model = %model_name,
        "request fingerprint"
    );
}

/// The turn's Anthropic-shaped usage, as a debug line: the cache economics a
/// sticky pin is meant to improve, visible per turn. Reads back what the
/// assembly wrote and delegates the field shape to
/// [`crate::translate::log_usage_trace`] — passthrough streams are raw bytes
/// and are not scanned, so the bridge paths carry the only usage evidence.
fn log_usage_trace(usage: &Value) {
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage.get("cache_read_input_tokens").and_then(Value::as_u64);
    let output = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    crate::translate::log_usage_trace(input, cached, output, "turn usage");
}

// ---------------------------------------------------------------------------
// Core forwarding logic
// ---------------------------------------------------------------------------

async fn forward(
    gw: Arc<Gateway>,
    path: &'static str,
    family: Family,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = guard(&headers) {
        return res;
    }
    if body.len() > MAX_BODY_BYTES {
        return spec_error(
            family,
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        );
    }

    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return spec_error(
                family,
                StatusCode::BAD_REQUEST,
                format!("decode request body: {e}"),
            )
        }
    };

    let requested = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if requested.is_empty() {
        return spec_error(family, StatusCode::BAD_REQUEST, "model is required");
    }

    // Request fingerprint, debug-gated: the default (info) output never
    // reaches here, so the hashing costs nothing unless asked for.
    if tracing::enabled!(tracing::Level::DEBUG) {
        log_fingerprint(&payload);
    }

    let route = match gw.config.resolve_route(&requested) {
        Ok(r) => r,
        // `NoEnabledTarget` (a route whose every target is disabled) becomes a
        // 503 inside `resolve_error`: 404 would misdescribe a route that
        // exists but may not serve.
        Err(e) => return resolve_error(StatusCode::NOT_FOUND, &e, family),
    };

    if family_for_path(path) != Some(family) {
        return spec_error(
            family,
            StatusCode::INTERNAL_SERVER_ERROR,
            "unsupported path",
        );
    }

    // The attempt chain. `static` and plain `load-balance` make exactly one
    // attempt (selection already answered); `failover` walks the chain in
    // order until one target answers or the budget runs out. A `load-balance`
    // route with `cache_affinity = true` re-uses that walk, led by the
    // conversation's sticky pick: the "route A is temporarily down" case is
    // handled by the same first-contact rule — the pinned target gets its try,
    // and its retryable failure moves the chain on like any other failover.
    // The budget is the chain length: every candidate gets exactly one try, so
    // a 3-target chain cannot retry a flaky primary three times and starve
    // the tertiary. Each attempt carries its position in the configured chain,
    // so a fallback serve can re-point the pin at the target that answered.
    let mut sticky: Option<[u8; 32]> = None;
    // The clock is read once here: a per-attempt read could flip at a minute
    // boundary and make one request's chain non-deterministic. Peak awareness
    // reorders the chain (cheap targets first, in-peak ones as the tail) for
    // every strategy, not just `peak-hours`.
    let clock = utc_peak_clock();
    let order: Vec<usize> = if route.peak_aware {
        peak_order(&route.targets, clock)
    } else {
        (0..route.targets.len()).collect()
    };
    // The chain borrows the route's own target list: `attempt_target` takes
    // `&Resolved`, so per-request `ProviderCfg` clones would only feed a
    // borrow ("hits must stay cheap"). The single-attempt arms share one
    // lazily-called expression — their position is only ever consumed by a
    // sticky re-point, which a no-key turn (or a non-affinity strategy)
    // never performs.
    let single = || {
        let index = gw.select_index_at(&route, clock);
        vec![(index, &route.targets[index])]
    };
    let attempts: Vec<(usize, &crate::config::Resolved)> = match route.strategy {
        crate::config::Strategy::Failover => {
            order.iter().map(|i| (*i, &route.targets[*i])).collect()
        }
        crate::config::Strategy::LoadBalance
            if route.cache_affinity && route.targets.len() >= 2 =>
        {
            match affinity_key(&payload) {
                Some(key) => {
                    // The pin leads; the rest of the peak-aware order follows,
                    // so a fallback turn still prefers a cheap target.
                    let pool = serving_pool(&route, clock);
                    let index = gw.select_affinity(&route, key, &pool);
                    sticky = Some(key);
                    chain_from_head(&order, &route.targets, index)
                }
                None => single(),
            }
        }
        // `peak-hours` keeps the walk: the cheap pick leads, and a retryable
        // failure still walks the rest — a target inside its peak window beats
        // no answer at all.
        crate::config::Strategy::PeakHours if route.targets.len() >= 2 => {
            order.iter().map(|i| (*i, &route.targets[*i])).collect()
        }
        _ => single(),
    };
    let budget = attempts.len();
    let mut first_error: Option<Response> = None;

    for (i, (chain_index, target)) in attempts.into_iter().enumerate() {
        let attempt = attempt_target(&gw, path, family, &headers, &payload, target).await;
        match attempt {
            // A response was produced, whichever path made it. For a spec
            // match, a non-2xx lands here too: relaying the provider's status
            // unchanged *is* the passthrough contract, and the retryable ones
            // were already peeled off in `classify`.
            Attempt::Responded(response) => {
                if i > 0 {
                    tracing::warn!(
                        target = %target.provider,
                        upstream_model = %target.upstream_model,
                        attempt = i + 1,
                        "failover: request served by a fallback target"
                    );
                    // Only a success actually served the turn: a relayed
                    // non-2xx ("Responded" is also the passthrough contract
                    // for errors) leaves the pin pointing where it was. The
                    // sticky path never re-points — select_affinity refreshed
                    // the clock on the hit — so this fires exactly when a
                    // fallback answered and the provider's copy of the prompt
                    // cache moved with it.
                    if response.status().is_success() {
                        if let Some(key) = sticky {
                            gw.repoint_affinity(&route, key, chain_index);
                        }
                    }
                }
                return response;
            }
            Attempt::Retry(res) => {
                // Keep the *first* target's error. When every target fails, the
                // client gets the primary's message — the one the user
                // configured, and the most likely to explain the real problem.
                // The last target's error would surface e.g. a tertiary's 429
                // for a route whose primary has an unreachable host.
                if first_error.is_none() {
                    first_error = Some(res);
                }
                if i + 1 == budget {
                    break;
                }
            }
            // Per-request failure: retrying would multiply latency to return
            // the same error, so it commits immediately.
            Attempt::Fatal(res) => return res,
        }
    }

    first_error.unwrap_or_else(|| {
        spec_error(
            family,
            StatusCode::BAD_GATEWAY,
            format!("all {budget} target(s) for {requested:?} failed"),
        )
    })
}

/// Build the spec-match passthrough POST for one target: the model field
/// rewritten, the URL joined from the provider's `base_url` and `path`, the
/// caller's filtered headers when given, auth injected, and provider extra
/// headers added.
///
/// Shared by [`attempt_target`]'s spec-match branch and the safeguards
/// reviewer's Anthropic-spec classifier call, so URL joining, the model
/// remap, and header handling cannot drift between the two. The classifier
/// builds its own fresh header map holding only `content-type` (never the
/// caller's headers), so no client credentials or protocol headers ride along.
#[allow(clippy::result_large_err)]
fn passthrough_request(
    gw: &Gateway,
    family: Family,
    target: &crate::config::Resolved,
    key: &str,
    path: &str,
    headers: Option<&HeaderMap>,
    mut payload: Value,
) -> Result<reqwest::RequestBuilder, Response> {
    payload["model"] = Value::String(target.upstream_model.clone());
    let rewritten = serde_json::to_vec(&payload).map_err(|e| {
        spec_error(
            family,
            StatusCode::BAD_REQUEST,
            format!("encode request body: {e}"),
        )
    })?;
    let url = format!(
        "{}/{}",
        target.provider_cfg.base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let mut req = gw.http.request(Method::POST, url);
    if let Some(headers) = headers {
        for (name, value) in filtered_request_headers(headers) {
            req = req.header(name, value);
        }
    }
    req = inject_auth(req, target.provider_cfg.spec, key);
    for (name, value) in provider_extra_headers(&target.provider_cfg) {
        req = req.header(name, value);
    }
    Ok(req.body(rewritten))
}

/// One attempt against one target, up to the first byte of the response.
///
/// The first-byte boundary is what governs this whole feature: once the first
/// upstream byte is in hand, the client's SSE stream is committed and there is
/// nothing left to fall over to. Nothing here buffers a response body — on
/// the passthrough route the boundary is `classify`, on the raw upstream; the
/// one conditioning buffer is the Auto mode review ([`passthrough_review`]),
/// which holds a non-streaming body (or the terminating SSE frame) only while
/// `[safeguards]` is configured. On the bridged route the boundary lives
/// inside `bridge`, which returns an `Attempt` sorted at its own boundary.
async fn attempt_target(
    gw: &Arc<Gateway>,
    path: &'static str,
    family: Family,
    headers: &HeaderMap,
    payload: &Value,
    target: &crate::config::Resolved,
) -> Attempt {
    let provider_spec = spec_of(target.provider_cfg.spec);
    tracing::info!(
        %path,
        provider = %target.provider,
        upstream_model = %target.upstream_model,
        ?family,
        upstream_spec = target.provider_cfg.spec.as_str(),
        "attempting target"
    );

    let key = match target.provider_cfg.api_key() {
        Ok(k) => k,
        Err(e) => {
            // A key that cannot be resolved here is a *config* failure, not an
            // upstream one — the same 401 for every target sharing that
            // provider, so retrying is pointless. Note the consequence under
            // `failover`: an unresolvable key on the primary no longer fails
            // loudly at request time, which is exactly why `doctor`'s
            // `key-resolvable` check exists.
            return Attempt::Fatal(spec_error(family, StatusCode::UNAUTHORIZED, format!("{e}")));
        }
    };

    if provider_spec == family {
        // Spec match: passthrough with only the model field rewritten — the
        // Auto mode review below is its sole conditional exception.
        let req = match passthrough_request(
            gw,
            family,
            target,
            &key,
            path,
            Some(headers),
            payload.clone(),
        ) {
            Ok(req) => req,
            Err(e) => return Attempt::Fatal(e),
        };
        return match req.send().await {
            Ok(upstream) => {
                // A spec-matched turn that carried `safeguards` while a review
                // route is configured: a provider that answered natively is
                // byte-forwarded; one that did not gets the review stamped in.
                if family == Family::Anthropic
                    && gw.safeguards.is_some()
                    && crate::safeguards::requests_review(payload)
                    && upstream.status().is_success()
                {
                    passthrough_review(gw, upstream, payload).await
                } else {
                    classify(upstream, &target.provider).await
                }
            }
            Err(e) => transport_attempt(e, &target.provider),
        };
    }

    // Spec mismatch: bridge Anthropic-spec clients to OpenAI-spec providers
    // (e.g. DeepSeek/GLM/Kimi via OpenCode Go). The reverse direction is not
    // bridged yet.
    if family == Family::Anthropic && provider_spec == Family::OpenAI {
        // `bridge` owns its own response conversion, so it cannot hand back a
        // raw upstream for `classify` — and it alone knows where its
        // first-contact boundary sits (a single-shot error is before it, a
        // mid-loop search failure is past it). So it returns an `Attempt`
        // sorted by its own boundary; this branch forwards it.
        return bridge(
            gw.clone(),
            target.clone(),
            key,
            headers.clone(),
            payload.clone(),
        )
        .await;
    }

    Attempt::Fatal(spec_error(
        family,
        StatusCode::BAD_REQUEST,
        format!(
            "provider {:?} speaks the {} spec; this endpoint requires the {} spec",
            target.provider,
            target.provider_cfg.spec,
            if family == Family::Anthropic {
                "anthropic"
            } else {
                "openai"
            }
        ),
    ))
}

/// Sort a bridged *contact* failure into an `Attempt`, by the status its
/// converted error carries.
///
/// Sound because of where this runs: every call site sits before the first
/// client byte — the streaming loop's pre-stream contact, buffered-loop
/// iteration 0, and the single-shot path's upstream contact (its post-2xx
/// body failures are `single_shot_bridge`'s own `Fatal`, because that model
/// run was already billed). The status is the one the failure preserved
/// (`upstream_error_response` keeps the upstream's; a transport failure is
/// the built 502). The passthrough route runs `classify` on the raw
/// upstream instead; `bridge` has no raw response to hand it.
fn bridged_attempt(response: Response) -> Attempt {
    let status = response.status();
    if is_retryable(status) {
        // Whether a next target exists is the attempt loop's knowledge, not
        // this classifier's — say what failed, not what happens next.
        tracing::warn!(%status, "bridged upstream failed with a retryable status");
        return Attempt::Retry(response);
    }
    Attempt::Responded(response)
}

/// The buffered search loop's sorting of its failures. Iteration 0 is still
/// first contact — nothing searched, nothing streamed — so a retryable status
/// moves the chain on. From iteration 1 the loop has already spent searches
/// on this target, and a retry would re-run them on the next one, which is
/// why a mid-loop failure stays a hard error (`Attempt::Fatal`).
fn search_loop_attempt(iteration: usize, response: Response) -> Attempt {
    if iteration == 0 {
        return bridged_attempt(response);
    }
    Attempt::Fatal(response)
}

/// Translate an Anthropic Messages request into an OpenAI chat-completions
/// request, forward it, and translate the response (or stream) back.
///
/// When the agentic search middleware is active (`[search]` configured and
/// the request declares a `web_search` server tool), the gateway runs the
/// Ollama-style middleware loop: it intercepts `web_search` tool calls,
/// executes them via the configured SearchProvider, appends the results to
/// the conversation, and re-invokes the model — never surfacing the loop to
/// the client, which just sees `server_tool_use` / `web_search_tool_result`
/// blocks followed by the final answer.
///
/// Returns an `Attempt` sorted at this function's own first-byte boundary,
/// the only place it is visible: contact failures classify by the status
/// preserved in the converted error ([`bridged_attempt`]); anything charged
/// before the classification — a post-2xx body read/decode, a mid-loop
/// search iteration — is `Fatal`, because a retry would re-pay runs the
/// upstream already completed.
async fn bridge(
    gw: Arc<Gateway>,
    resolved: crate::config::Resolved,
    key: String,
    headers: HeaderMap,
    payload: Value,
) -> Attempt {
    // The client's requested model id, taken from the payload rather than
    // threaded through as its own argument: it is only ever used for
    // daisy-chaining into `bridge` from the attempt loop, where the payload is
    // already in hand. `bridge`'s one other caller passes them in lockstep.
    let requested = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut payload = payload;
    let stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let input_estimate = estimate_tokens(&payload);
    // What the client asked for, which has to shape the *response*: a thinking
    // block is only part of the contract when the request asked for thinking,
    // and `stop_sequences` are matched locally rather than forwarded upstream.
    let opts = crate::translate::ResponseOptions::from_request(&payload);

    // The Auto mode review ask rides server-side: the OpenAI format has no
    // slot for `safeguards` (the translation drops it), and every response
    // field the bridge emits is synthesized here — so nothing native can
    // answer the review. Gated on a configured reviewer first: with no
    // `[safeguards] review_route` the feature is off, and a request that
    // carries `safeguards` keeps today's shape without paying for a
    // transcript clip nobody will read. The transcript is clipped once; the
    // loop iterations never change the conversation the client sent.
    let safeguards = (gw.safeguards.is_some() && crate::safeguards::requests_review(&payload))
        .then(|| payload.get("safeguards").cloned().unwrap_or(Value::Null));
    let transcript = safeguards
        .as_ref()
        .map(|_| crate::safeguards::clip_transcript(&payload));

    // Without a configured search provider, server tools are unexecutable —
    // drop them so the model never emits a tool call nobody would answer.
    if gw.search.is_none() {
        strip_server_tools(&mut payload);
    }

    let openai_payload =
        match crate::translate::request_to_openai(&payload, &resolved.upstream_model) {
            Ok(v) => v,
            Err(e) => {
                return Attempt::Fatal(anthropic_error(
                    StatusCode::BAD_REQUEST,
                    format!("bridge request: {e}"),
                ))
            }
        };

    let tool_count = openai_payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|t| t.len())
        .unwrap_or(0);
    let search = match (&gw.search, has_turnpike_search_tool(&openai_payload)) {
        (Some(s), true) => s.clone(),
        _ => {
            // No middleware in play: single upstream call, then the existing
            // streaming / non-streaming translation paths.
            tracing::info!(
                %requested,
                upstream = %resolved.upstream_model,
                stream,
                tools = tool_count,
                middleware = "off",
                "bridge: single-shot path"
            );
            return single_shot_bridge(
                gw,
                resolved,
                key,
                headers,
                openai_payload,
                requested,
                stream,
                input_estimate,
                &opts,
                safeguards,
                transcript,
            )
            .await;
        }
    };
    let configured_loops = gw.search_max_loops;
    let max_loops = request_search_budget(configured_loops, &payload);
    if max_loops != configured_loops {
        tracing::info!(
            %requested,
            max_loops = configured_loops,
            clamped_to = max_loops,
            "search loop budget tightened by the tool's max_uses"
        );
    }
    tracing::info!(
        %requested,
        upstream = %resolved.upstream_model,
        stream,
        tools = tool_count,
        middleware = "search",
        max_loops,
        "bridge: agentic search middleware active"
    );

    // A streaming client takes the live path: every iteration is streamed
    // from the upstream and forwarded as it arrives, so the answer is
    // incremental and the searches run *inside* the client's stream rather
    // than before it. The non-streaming path below stays buffered — there is
    // no stream to interleave with, and it is the reference implementation.
    if stream {
        return bridged_attempt(
            search_loop_streaming(
                gw,
                resolved,
                key,
                headers,
                openai_payload,
                requested,
                input_estimate,
                opts,
                search,
                max_loops,
                safeguards,
                transcript,
            )
            .await,
        );
    }

    // --- Agentic middleware loop (non-streaming) ---------------------------
    let mut history = openai_payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut loop_template = openai_payload.clone();
    loop_template["stream"] = json!(false);
    if let Some(obj) = loop_template.as_object_mut() {
        obj.remove("stream_options");
    }
    // Normalize once, on the template, so iteration 0 cannot carry a forced
    // choice either. Doing it per-iteration was the original bug: iteration 0
    // forwarded the client's forced choice, a reasoning-mode upstream 400'd it,
    // and `upstream_error_response` handed that 400 straight to the client
    // without a single search having run.
    if relax_forced_tool_choice(&mut loop_template) {
        tracing::info!(
            middleware = "search",
            "relaxed a forced tool_choice to \"auto\" for the loop"
        );
    }

    let mut trace: Vec<Value> = Vec::new();
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    // Raw cache-read counts, summed in provider units and split at the end —
    // `input_tokens` must be the uncached remainder (Anthropic semantics), so
    // the subtraction happens after the loop, not per iteration.
    let mut total_cached = 0u64;
    let mut saw_cache = false;
    let mut final_openai: Option<Value> = None;

    for iteration in 0..=max_loops {
        let mut req_payload = loop_template.clone();
        req_payload["messages"] = Value::Array(history.clone());
        if iteration > 0 {
            // The template's forced choices were already relaxed (see
            // `relax_forced_tool_choice`), so this is normally a no-op. It
            // stays as the loop's own guarantee: once a search has executed,
            // nothing can force another one, whatever the client pinned.
            req_payload["tool_choice"] = json!("auto");
        }

        let upstream = match send_openai_chat(&gw, &resolved, &key, &headers, &req_payload).await {
            Ok(r) => r,
            Err(res) => return search_loop_attempt(iteration, res),
        };
        let upstream = match upstream_error_response(upstream).await {
            Ok(r) => r,
            Err(res) => return search_loop_attempt(iteration, res),
        };
        let openai_json: Value = match upstream.json().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "search loop: upstream 2xx was not JSON");
                // Past the contact boundary: the 2xx means this target's run
                // completed and was billed — commit, don't re-pay.
                return Attempt::Fatal(anthropic_error(
                    StatusCode::BAD_GATEWAY,
                    format!("decode upstream: {e}"),
                ));
            }
        };
        let prompt = openai_json
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        total_input += prompt;
        total_output += openai_json
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if let Some(c) = openai_json
            .pointer("/usage/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
        {
            saw_cache = true;
            // Clamped per iteration, as `split_usage` clamps per response: an
            // upstream that over-reports must not inflate the summed reads
            // past the summed prompts.
            total_cached += c.min(prompt);
        }

        let calls = openai_json
            .pointer("/choices/0/message/tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let all_turnpike = !calls.is_empty()
            && calls.iter().all(|c| {
                c.pointer("/function/name").and_then(Value::as_str) == Some(TURNPIKE_SEARCH_TOOL)
            });
        // A length-limited turn's calls were cut off mid-input: a truncated
        // `web_search` must not be executed; the turn ends as `max_tokens`
        // (`map_finish` outranks `tool_use`) with the unexecuted call dropped
        // by the trim below.
        let truncated = openai_json
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            == Some("length");
        tracing::info!(
            iteration,
            tool_calls = calls.len(),
            all_turnpike,
            truncated,
            usage_in = total_input,
            usage_out = total_output,
            "search loop: upstream responded"
        );

        if !all_turnpike || truncated {
            final_openai = Some(openai_json);
            break;
        }
        if iteration == max_loops {
            tracing::warn!(loops = max_loops, "search loop budget exhausted");
            final_openai = Some(openai_json);
            break;
        }

        // Append the assistant tool-call turn, then execute each search and
        // append the results as tool messages.
        history.push(assistant_tool_call_turn(&calls));
        let (trace_blocks, tool_messages) = execute_search_calls(&search, &calls, iteration).await;
        trace.extend(trace_blocks);
        history.extend(tool_messages);
    }

    tracing::info!(
        %requested,
        usage_in = total_input,
        usage_out = total_output,
        trace_blocks = trace.len(),
        "search loop complete: assembling final response"
    );

    let final_openai = final_openai.unwrap_or_else(|| {
        json!({
            "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": ""}}],
            "usage": {"prompt_tokens": total_input, "completion_tokens": total_output}
        })
    });

    let mut response = crate::translate::response_to_anthropic(
        &final_openai,
        &requested,
        &crate::translate::new_message_id(),
        &opts,
    );

    // The loop-limit case can leave an unexecuted web_search tool_use in the
    // final message; the client never asked to execute it, so drop it.
    if let Some(arr) = response.get_mut("content").and_then(Value::as_array_mut) {
        arr.retain(|b| {
            !(b.get("type").and_then(Value::as_str) == Some("tool_use")
                && b.get("name").and_then(Value::as_str) == Some(TURNPIKE_SEARCH_TOOL))
        });
        if arr.is_empty() {
            arr.push(json!({"type": "text", "text": "(no final answer produced)"}));
        }
    }

    // Prepend the search trace: server_tool_use + web_search_tool_result
    // pairs, which Claude clients render natively ("Searching the web…",
    // citation chips, source list).
    let mut content = trace;
    if let Some(arr) = response.get("content").and_then(Value::as_array) {
        content.extend(arr.iter().cloned());
    }
    response["content"] = Value::Array(content);

    // Usage spans every loop iteration. Anthropic semantics: `input_tokens`
    // is the uncached remainder, so the summed cache reads come back out of
    // it; the key is omitted entirely when no iteration reported cache data.
    response["usage"]["input_tokens"] = json!(total_input.saturating_sub(total_cached));
    if saw_cache {
        response["usage"]["cache_read_input_tokens"] = json!(total_cached);
    }
    response["usage"]["output_tokens"] = json!(total_output);
    log_usage_trace(&response["usage"]);

    let stop_reason = response
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("?")
        .to_string();
    let block_count = response
        .get("content")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    tracing::info!(
        %requested,
        stop_reason = %stop_reason,
        blocks = block_count,
        "final response assembled"
    );

    // Auto mode review (see `safeguards_review`): the buffered client gets
    // top-level results on the assembled envelope.
    stamp_nonstream_review(&gw, &safeguards, &transcript, &mut response).await;

    // No `if stream` here: a streaming client never reaches this loop — it
    // took `search_loop_streaming` above, which renders SSE live. This path
    // exists for the client that asked for JSON.
    Attempt::Responded(Json(response).into_response())
}

/// The assistant turn that carried `calls`, in the shape OpenAI expects it
/// echoed back before the `tool` messages.
fn assistant_tool_call_turn(calls: &[Value]) -> Value {
    json!({
        "role": "assistant",
        "content": Value::Null,
        "tool_calls": calls,
    })
}

/// Execute one turn's `web_search` calls.
///
/// Returns the client-visible trace blocks alongside the `role:"tool"`
/// messages to append to the conversation. Shared by the buffered and the
/// live loop so the two cannot diverge on what a search *means* — the
/// difference between them is when the bytes reach the client, not what is
/// searched.
async fn execute_search_calls(
    search: &crate::search::SearchManager,
    calls: &[Value],
    iteration: usize,
) -> (Vec<Value>, Vec<Value>) {
    let mut trace = Vec::new();
    let mut messages = Vec::new();
    for call in calls {
        let id = call
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("call_search")
            .to_string();
        // A length-truncated or garbled call may carry no usable query; never
        // run a real search on `""` — answer the call with an error result
        // instead (the block grammar still closes).
        let query = call
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.get("query").and_then(Value::as_str).map(String::from))
            .filter(|q| !q.trim().is_empty());

        let (result_content, trace_blocks) = match query.as_deref() {
            Some(query) => match search.search(query).await {
                Ok(results) => {
                    tracing::info!(
                        iteration,
                        %query,
                        results = results.len(),
                        "search middleware: executed"
                    );
                    let blocks = search_trace_blocks(&id, query, &results);
                    (crate::search::format_results(&results), blocks)
                }
                Err(e) => {
                    tracing::warn!(error = %e, iteration, %query, "search middleware failed");
                    let blocks = search_trace_error_blocks(&id, query, &e);
                    (format!("web search failed: {e}"), blocks)
                }
            },
            None => {
                let e = crate::search::SearchError::Api("search call had no query".into());
                tracing::warn!(iteration, "search middleware: search call had no query");
                let blocks = search_trace_error_blocks(&id, "", &e);
                (format!("web search failed: {e}"), blocks)
            }
        };
        trace.extend(trace_blocks);
        messages.push(json!({
            "role": "tool",
            "tool_call_id": id,
            "content": result_content,
        }));
    }
    (trace, messages)
}

/// The streaming half of the middleware loop.
///
/// Every iteration is streamed from the upstream and forwarded as it arrives,
/// so the client paints tokens while the model is still generating — including
/// the iteration that only asks for a search. This is Anthropic's own
/// server-tool grammar: `server_tool_use` blocks stream as the model produces
/// them, the loop executes the searches at that turn's `finish_reason`, emits
/// `web_search_tool_result`, and re-invokes on the same SSE stream.
///
/// Iteration 0's connection is made *before* the response is built, so a
/// transport failure or a non-2xx still reaches the client as an HTTP error
/// rather than as a half-open SSE stream — the first-byte boundary the
/// failover design depends on. A later iteration's failure can only be
/// mid-stream, and ends the stream.
#[allow(clippy::too_many_arguments)]
async fn search_loop_streaming(
    gw: Arc<Gateway>,
    resolved: crate::config::Resolved,
    key: String,
    headers: HeaderMap,
    openai_payload: Value,
    requested: String,
    input_estimate: u64,
    opts: crate::translate::ResponseOptions,
    search: Arc<crate::search::SearchManager>,
    max_loops: usize,
    safeguards: Option<Value>,
    transcript: Option<String>,
) -> Response {
    let history = openai_payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut loop_template = openai_payload.clone();
    loop_template["stream"] = json!(true);
    loop_template["stream_options"] = json!({"include_usage": true});
    // Relaxed on the template so iteration 0 cannot carry a forced choice
    // either: a reasoning-mode upstream rejects one outright, and a pin to
    // turnpike's own alias would re-force a search on every iteration.
    if relax_forced_tool_choice(&mut loop_template) {
        tracing::info!(
            middleware = "search",
            "relaxed a forced tool_choice to \"auto\" for the loop"
        );
    }

    let mut first = loop_template.clone();
    first["messages"] = Value::Array(history.clone());
    let upstream = match send_openai_chat(&gw, &resolved, &key, &headers, &first).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let upstream = match upstream_error_response(upstream).await {
        Ok(r) => r,
        Err(res) => return res,
    };

    // Built outside the stream block so the converter — not a borrow of `opts`
    // — is what gets moved in: the body must be `'static`.
    let converter = crate::translate::stream::StreamConverter::new(
        crate::translate::new_message_id(),
        requested.clone(),
        input_estimate,
    )
    .with_options(&opts)
    .with_server_tools(vec![TURNPIKE_SEARCH_TOOL.to_string()])
    .defer_finish(true)
    .capture_tool_uses(safeguards.is_some());

    let body = async_stream::stream! {
        let mut converter = converter;
        let mut upstream = Some(upstream);
        let mut history = history;
        let loop_template = loop_template;
        let mut total_input = 0u64;
        let mut total_output = 0u64;
        // Raw cache-read counts, summed in provider units and split at the
        // end — the same invariant as the buffered loop: `input_tokens` is
        // the uncached remainder.
        let mut total_cached = 0u64;
        let mut saw_cache = false;
        let mut iteration = 0usize;
        let mut final_stop: Option<String> = None;
        // The client tool calls of the turn that ends the conversation, read
        // before `end_iteration` clears the converter's tool state.
        let mut final_tools: Vec<(String, Value)> = Vec::new();
        let mut emitted_answer = false;
        // Hoisted above the loop: the terminating events are framed into the
        // same buffer after it, and every yield drains it anyway.
        let mut out = String::new();

        loop {
            let Some(resp) = upstream.take() else { break };
            let mut calls: Vec<Value> = Vec::new();
            let mut buf: Vec<u8> = Vec::new();
            let mut stream = Box::pin(resp.bytes_stream());

            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let bytes = match chunk {
                    Ok(b) => b,
                    Err(e) => {
                        // The response is committed — status 200, SSE, and the
                        // searches' `server_tool_use` blocks are already on the
                        // wire — so a mid-body transport failure cannot change
                        // the status (aborting instead truncates the stream at
                        // the client). The terminal error event is the only
                        // honest grammar left.
                        for event in
                            converter.error_event("api_error", &format!("upstream stream failed: {e}"))
                        {
                            out += &crate::translate::format_sse(&event.name, &event.data);
                        }
                        if !out.is_empty() {
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
                        }
                        return;
                    }
                };
                buf.extend_from_slice(&bytes);
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&buf[..=pos]).into_owned();
                    buf.drain(..=pos);
                    let line = line.trim_end_matches(['\r', '\n']);
                    let Some(payload) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let payload = payload.trim();
                    if payload == "[DONE]" {
                        break;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(payload) else {
                        continue;
                    };
                    // Accumulated alongside the conversion: the converter frames
                    // the blocks, the loop needs the arguments to execute them.
                    if let Some(list) = v
                        .pointer("/choices/0/delta/tool_calls")
                        .and_then(Value::as_array)
                    {
                        for c in list {
                            let idx = c.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            // Seeded complete. The accumulated call is replayed
                            // upstream as the assistant turn, and OpenAI requires
                            // `type` on a tool call — a slot built only from the
                            // deltas that happened to arrive is rejected as
                            // malformed, which kills the loop on iteration 1.
                            while calls.len() <= idx {
                                calls.push(json!({
                                    "type": "function",
                                    "id": format!("call_{idx}"),
                                    "function": {"name": "", "arguments": ""},
                                }));
                            }
                            if let Some(id) = c.get("id").and_then(Value::as_str) {
                                if !id.is_empty() {
                                    calls[idx]["id"] = json!(id);
                                }
                            }
                            if let Some(n) = c.pointer("/function/name").and_then(Value::as_str) {
                                if !n.is_empty() {
                                    calls[idx]["function"]["name"] = json!(n);
                                }
                            }
                            if let Some(a) =
                                c.pointer("/function/arguments").and_then(Value::as_str)
                            {
                                let prev = calls[idx]
                                    .pointer("/function/arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                calls[idx]["function"]["arguments"] =
                                    json!(format!("{prev}{a}"));
                            }
                        }
                    }
                    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
                        let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                        total_input += prompt;
                        total_output +=
                            u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(c) = u
                            .pointer("/prompt_tokens_details/cached_tokens")
                            .and_then(Value::as_u64)
                        {
                            saw_cache = true;
                            total_cached += c.min(prompt);
                        }
                    }
                    for event in converter.process(&v) {
                        if event.name == "content_block_delta"
                            && event
                                .data
                                .pointer("/delta/text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| !t.is_empty())
                        {
                            emitted_answer = true;
                        }
                        out += &crate::translate::format_sse(&event.name, &event.data);
                    }
                    if converter.stopped() {
                        break;
                    }
                }
                if !out.is_empty() {
                    yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
                }
                if converter.stopped() {
                    break;
                }
                if converter.errored() {
                    break;
                }
            }

            // An in-band error already emitted the terminal error event; the
            // loop cannot search-and-re-invoke after it, and
            // `finish_message`/`end_iteration` are no-ops past it.
            if converter.errored() {
                break;
            }

            let all_turnpike = !calls.is_empty()
                && calls.iter().all(|c| {
                    c.pointer("/function/name").and_then(Value::as_str)
                        == Some(TURNPIKE_SEARCH_TOOL)
                });
            // Usage is summed from the raw chunks above, which is the only
            // place `include_usage` reports it per iteration. The client tool
            // calls are read before `end_iteration` clears the converter's
            // tool map — and only when the reviewer is on and the iteration
            // could end the conversation (an all-search iteration has no
            // client tool calls to judge), so the default path pays nothing.
            let iteration_tools = if safeguards.is_some() && !all_turnpike {
                converter.emitted_tool_uses()
            } else {
                Vec::new()
            };
            let (stop, _usage) = converter.end_iteration();
            final_tools = iteration_tools;
            tracing::info!(
                iteration,
                tool_calls = calls.len(),
                all_turnpike,
                usage_in = total_input,
                usage_out = total_output,
                "search loop: iteration complete"
            );

            // A stop sequence ends the turn for good, whatever the model did
            // next; `finish_message` reports it.
            if converter.stopped() {
                break;
            }
            if !all_turnpike {
                // A response mixing `web_search` with a client tool call has
                // already streamed the search's `server_tool_use` block; close
                // it with an error result so the turn does not end on a
                // dangling server tool (the same grammar rule the max_tokens
                // branch below enforces for a truncated call).
                let e = crate::search::SearchError::Api(
                    "search not executed: turn also requested a client tool".into(),
                );
                for call in &calls {
                    if call.pointer("/function/name").and_then(Value::as_str)
                        != Some(TURNPIKE_SEARCH_TOOL)
                    {
                        continue;
                    }
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("call_search");
                    for block in search_trace_error_blocks(id, "", &e) {
                        if block.get("type").and_then(Value::as_str)
                            == Some("web_search_tool_result")
                        {
                            for event in converter.emit_block(&block) {
                                out += &crate::translate::format_sse(&event.name, &event.data);
                            }
                        }
                    }
                }
                final_stop = stop;
                break;
            }

            // A length-limited search call was cut off mid-JSON: never run it
            // as a query. Its `server_tool_use` block is already on the wire,
            // though, and a dangling one is invalid grammar — close it with an
            // error result and end the turn at `max_tokens`.
            if stop.as_deref() == Some("max_tokens") {
                let e = crate::search::SearchError::Api("tool call truncated".into());
                for call in &calls {
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("call_search");
                    for block in search_trace_error_blocks(id, "", &e) {
                        if block.get("type").and_then(Value::as_str)
                            == Some("web_search_tool_result")
                        {
                            for event in converter.emit_block(&block) {
                                out += &crate::translate::format_sse(&event.name, &event.data);
                            }
                        }
                    }
                }
                if !out.is_empty() {
                    yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
                }
                final_stop = stop;
                break;
            }

            // The budget-exhausted turn must still run its searches: its
            // `server_tool_use` blocks are already on the wire, and a dangling
            // one is invalid grammar. The buffered path drops them instead,
            // because there they were never sent.
            let last = iteration >= max_loops;
            if last {
                tracing::warn!(loops = max_loops, "search loop budget exhausted");
            }
            history.push(assistant_tool_call_turn(&calls));
            let (trace, tool_messages) = execute_search_calls(&search, &calls, iteration).await;
            // Only the *result* blocks. The converter already streamed each
            // search's `server_tool_use` block — with its `input_json_delta` —
            // as the model produced the call, so emitting the trace's own
            // `server_tool_use` would duplicate the block on the wire. The
            // buffered path needs the whole pair because it never streamed the
            // call.
            for block in trace.iter().filter(|b| {
                b.get("type").and_then(Value::as_str) == Some("web_search_tool_result")
            }) {
                for event in converter.emit_block(block) {
                    out += &crate::translate::format_sse(&event.name, &event.data);
                }
            }
            if !out.is_empty() {
                yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
            }
            history.extend(tool_messages);
            if last {
                break;
            }
            iteration += 1;

            let mut req_payload = loop_template.clone();
            req_payload["messages"] = Value::Array(history.clone());
            req_payload["tool_choice"] = json!("auto");
            let next = match send_openai_chat(&gw, &resolved, &key, &headers, &req_payload).await {
                Ok(r) => r,
                Err(res) => {
                    let status = res.status();
                    for event in converter.error_event(
                        anthropic_error_type(status),
                        &format!("search loop: upstream unavailable ({status})"),
                    ) {
                        out += &crate::translate::format_sse(&event.name, &event.data);
                    }
                    if !out.is_empty() {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
                    }
                    return;
                }
            };
            match upstream_error_response(next).await {
                Ok(r) => upstream = Some(r),
                Err(res) => {
                    let status = res.status();
                    for event in converter.error_event(
                        anthropic_error_type(status),
                        &format!("search loop: upstream error ({status})"),
                    ) {
                        out += &crate::translate::format_sse(&event.name, &event.data);
                    }
                    if !out.is_empty() {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut out)));
                    }
                    return;
                }
            }
        }

        // A turn that produced only searches leaves no answer; say so, as the
        // buffered path does. Not after a terminal error — nothing follows
        // the error event.
        if !emitted_answer
            && final_stop.is_none()
            && !converter.stopped()
            && !converter.errored()
        {
            for event in converter.emit_text_block("(no final answer produced)") {
                out += &crate::translate::format_sse(&event.name, &event.data);
            }
        }
        let mut usage = json!({
            "input_tokens": total_input.saturating_sub(total_cached),
            "output_tokens": total_output,
        });
        if saw_cache {
            usage["cache_read_input_tokens"] = json!(total_cached);
        }
        log_usage_trace(&usage);
        // Auto mode review: the turn's client tool calls were streamed as
        // `tool_use` blocks; their verdicts ride the terminating delta. After
        // a terminal error nothing follows the error event.
        if let (Some(sg), Some(tr)) = (safeguards.as_ref(), transcript.as_deref()) {
            if !converter.errored() {
                converter
                    .set_safeguard_results(review_envelope(&gw, sg, tr, &final_tools).await);
            }
        }
        // Content events (the placeholder block, if any) must precede the
        // terminating `message_delta`/`message_stop`, never follow them.
        if !out.is_empty() {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(out));
        }
        let tail = converter.finish_message(final_stop.as_deref().unwrap_or("end_turn"), &usage);
        if !tail.is_empty() {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(tail));
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|e| {
            anthropic_error(StatusCode::BAD_GATEWAY, format!("stream setup failed: {e}"))
        })
}

/// The original single-request bridge path: translate, forward, translate
/// back — streaming passthrough for SSE clients, JSON otherwise.
///
/// Owns its own Attempt sort: the upstream contact (transport, then any
/// non-2xx) classifies through [`bridged_attempt`], but a 2xx body that
/// fails to read or decode is `Fatal` — the model run on this target
/// completed and was billed, so a re-send would pay for it twice.
#[allow(clippy::too_many_arguments)]
async fn single_shot_bridge(
    gw: Arc<Gateway>,
    resolved: crate::config::Resolved,
    key: String,
    headers: HeaderMap,
    openai_payload: Value,
    requested: String,
    stream: bool,
    input_estimate: u64,
    opts: &crate::translate::ResponseOptions,
    safeguards: Option<Value>,
    transcript: Option<String>,
) -> Attempt {
    let body = match serde_json::to_vec(&openai_payload) {
        Ok(v) => v,
        Err(e) => {
            return Attempt::Fatal(anthropic_error(
                StatusCode::BAD_REQUEST,
                format!("bridge encode: {e}"),
            ))
        }
    };

    let mut req = gw.http.request(Method::POST, upstream_chat_url(&resolved));
    for (name, value) in filtered_request_headers(&headers) {
        req = req.header(name, value);
    }
    req = inject_auth(req, crate::config::Spec::Openai, &key);
    for (name, value) in provider_extra_headers(&resolved.provider_cfg) {
        req = req.header(name, value);
    }
    req = req.body(body);

    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "bridged upstream request failed");
            return bridged_attempt(transport_error(e, &resolved.provider));
        }
    };

    let upstream = match upstream_error_response(upstream).await {
        Ok(r) => r,
        Err(res) => return bridged_attempt(res),
    };

    if stream {
        tracing::info!(%requested, "bridge: streaming passthrough to client");
        Attempt::Responded(bridged_stream_response(
            gw.clone(),
            upstream,
            requested,
            input_estimate,
            opts.clone(),
            safeguards,
            transcript,
        ))
    } else {
        let bytes = match upstream.bytes().await {
            Ok(b) => b,
            Err(e) => {
                // Past the contact boundary: the 2xx means this target's
                // model run completed and was billed — commit, don't re-pay.
                return Attempt::Fatal(anthropic_error(
                    StatusCode::BAD_GATEWAY,
                    format!("upstream read failed: {e}"),
                ));
            }
        };
        let openai_json: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                // Make non-JSON 2xx bodies diagnosable instead of an opaque
                // serde error (e.g. HTML error pages, leftover compression).
                let preview: String = bytes
                    .iter()
                    .take(120)
                    .map(|b| {
                        if b.is_ascii_graphic() || *b == b' ' {
                            *b as char
                        } else {
                            '.'
                        }
                    })
                    .collect();
                tracing::warn!(error = %e, preview = %preview, "bridge: upstream 2xx was not JSON");
                // Same boundary: the run was billed; commit.
                return Attempt::Fatal(anthropic_error(
                    StatusCode::BAD_GATEWAY,
                    format!("decode upstream: {e} (body starts with: {preview})"),
                ));
            }
        };
        let mut response = crate::translate::response_to_anthropic(
            &openai_json,
            &requested,
            &crate::translate::new_message_id(),
            opts,
        );
        log_usage_trace(&response["usage"]);

        // Auto mode review (see `safeguards_review`): the buffered client gets
        // top-level results on the assembled envelope.
        stamp_nonstream_review(&gw, &safeguards, &transcript, &mut response).await;

        Attempt::Responded(Json(response).into_response())
    }
}

/// Build and send one OpenAI chat-completions request against the resolved
/// provider. Returns the raw response, or an error Response on transport
/// failure — built once by [`transport_error`], so the passthrough and
/// bridged spellings cannot drift (status checking is the caller's job).
#[allow(clippy::result_large_err)]
async fn send_openai_chat(
    gw: &Gateway,
    resolved: &crate::config::Resolved,
    key: &str,
    headers: &HeaderMap,
    payload: &Value,
) -> Result<reqwest::Response, Response> {
    let body = match serde_json::to_vec(payload) {
        Ok(v) => v,
        Err(e) => {
            return Err(anthropic_error(
                StatusCode::BAD_REQUEST,
                format!("bridge encode: {e}"),
            ))
        }
    };
    let mut req = gw.http.request(Method::POST, upstream_chat_url(resolved));
    for (name, value) in filtered_request_headers(headers) {
        req = req.header(name, value);
    }
    req = inject_auth(req, crate::config::Spec::Openai, key);
    for (name, value) in provider_extra_headers(&resolved.provider_cfg) {
        req = req.header(name, value);
    }
    req = req.body(body);
    let started = std::time::Instant::now();
    match req.send().await {
        Ok(r) => {
            tracing::info!(
                status = %r.status(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "bridge: upstream responded"
            );
            Ok(r)
        }
        Err(e) => {
            tracing::warn!(error = %e, "bridged upstream request failed");
            Err(transport_error(e, &resolved.provider))
        }
    }
}

fn upstream_chat_url(resolved: &crate::config::Resolved) -> String {
    format!(
        "{}/v1/chat/completions",
        resolved.provider_cfg.base_url.trim_end_matches('/')
    )
}

/// Map a non-2xx upstream response into an Anthropic error Response.
/// Passes the response through unchanged for 2xx statuses.
#[allow(clippy::result_large_err)]
async fn upstream_error_response(
    upstream: reqwest::Response,
) -> Result<reqwest::Response, Response> {
    let status = upstream.status();
    if status.is_success() {
        tracing::debug!(%status, "bridge: upstream 2xx");
        return Ok(upstream);
    }
    let text = upstream.text().await.unwrap_or_default();
    tracing::warn!(%status, body = %text.chars().take(300).collect::<String>(), "bridge: upstream error");
    let msg = crate::translate::error_to_anthropic(&text)
        .map(|(m, _)| m)
        .unwrap_or_else(|| {
            if text.is_empty() {
                "upstream error".into()
            } else {
                text.chars().take(500).collect()
            }
        });
    let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    Err(anthropic_error(code, msg))
}

// ---------------------------------------------------------------------------
// Agentic search middleware helpers
// ---------------------------------------------------------------------------

const TURNPIKE_SEARCH_TOOL: &str = "web_search";

/// The loop's budget for one request: `[search] max_loops`, tightened —
/// one-way — by any declared `web_search` tool's `max_uses`.
///
/// `max_uses` is how a client caps gateway-executed searches (the budget is
/// what the operator allowed the gateway to spend). Omitted, zero, or
/// non-numeric keeps the configured budget; a larger value cannot raise it.
fn request_search_budget(configured: usize, payload: &Value) -> usize {
    let mut budget = configured;
    let tools = payload.get("tools").and_then(Value::as_array);
    for tool in tools.into_iter().flatten() {
        let is_search = tool
            .get("type")
            .and_then(Value::as_str)
            .map(|ty| ty.starts_with("web_search"))
            .unwrap_or(false);
        if !is_search {
            continue;
        }
        // Anthropic types `max_uses` as a number, not a strict integer;
        // `as_f64` accepts the `5.0` spelling a raw `as_u64` would drop.
        let uses = tool
            .get("max_uses")
            .and_then(|m| m.as_u64().or_else(|| m.as_f64().map(|f| f as u64)))
            .filter(|u| *u > 0);
        if let Some(uses) = uses {
            budget = budget.min(uses as usize);
        }
    }
    budget
}

/// True when the bridged OpenAI request advertises a turnpike-executed tool.
fn has_turnpike_search_tool(openai_payload: &Value) -> bool {
    openai_payload
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools.iter().any(|t| {
                t.pointer("/function/name").and_then(Value::as_str) == Some(TURNPIKE_SEARCH_TOOL)
            })
        })
        .unwrap_or(false)
}

/// Relax a *forced* OpenAI `tool_choice` to `"auto"`, for the search loop's
/// request template. Returns true when it rewrote the choice.
///
/// The middleware executes `web_search` itself, so a forced choice breaks the
/// loop in two ways: reasoning-mode upstreams reject one outright — 400
/// `invalid_request_error: Thinking mode does not support this tool_choice`,
/// reported live against a `{"type":"tool","name":"web_search"}` pin and
/// against `{"type":"any"}` — and a pin to turnpike's own search alias would
/// re-force a search on every iteration instead of letting the model answer.
///
/// `"auto"`/`"none"` and a pin to any *other* tool pass through untouched: the
/// client's contract for its own tools is not the middleware's to rewrite, and
/// such a request is the same one the non-middleware path forwards verbatim.
fn relax_forced_tool_choice(payload: &mut Value) -> bool {
    let forced = match payload.get("tool_choice") {
        // OpenAI's only unforced string values are "auto" and "none";
        // Anthropic's `any` arrives here as "required".
        Some(Value::String(s)) => s != "auto" && s != "none",
        Some(v) => {
            v.pointer("/function/name").and_then(Value::as_str) == Some(TURNPIKE_SEARCH_TOOL)
        }
        None => false,
    };
    if forced {
        payload["tool_choice"] = json!("auto");
    }
    forced
}

/// Remove Anthropic server-tool declarations (web_search_*) whose execution
/// turnpike cannot take over (no search provider configured).
fn strip_server_tools(payload: &mut Value) {
    if let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|t| {
            let ttype = t.get("type").and_then(Value::as_str).unwrap_or("");
            !ttype.starts_with("web_search")
        });
    }
}

/// server_tool_use + web_search_tool_result pair for the client-visible
/// response, in the same shapes Anthropic emits for its server tools.
fn search_trace_blocks(
    tool_use_id: &str,
    query: &str,
    results: &[crate::search::SearchResult],
) -> Vec<Value> {
    let use_block = json!({
        "type": "server_tool_use",
        "id": tool_use_id,
        "name": TURNPIKE_SEARCH_TOOL,
        "input": {"query": query},
    });
    let result_block = json!({
        "type": "web_search_tool_result",
        "tool_use_id": tool_use_id,
        "content": results
            .iter()
            .map(|r| json!({
                "type": "web_search_result",
                "url": r.url,
                "title": r.title,
                "encrypted_index": null,
            }))
            .collect::<Vec<_>>(),
    });
    vec![use_block, result_block]
}

/// The Anthropic `error_code` for a failed search.
///
/// Only the codes turnpike can actually distinguish: a provider rate limit is
/// the one case it can see. Everything else — a transport failure, an
/// unparseable body, a provider-reported error — is `unavailable`, which is
/// what Anthropic means by "an internal error occurred".
fn search_error_code(e: &crate::search::SearchError) -> &'static str {
    match e {
        crate::search::SearchError::Http(err)
            if err.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) =>
        {
            "too_many_requests"
        }
        _ => "unavailable",
    }
}

fn search_trace_error_blocks(
    tool_use_id: &str,
    query: &str,
    error: &crate::search::SearchError,
) -> Vec<Value> {
    vec![
        json!({
            "type": "server_tool_use",
            "id": tool_use_id,
            "name": TURNPIKE_SEARCH_TOOL,
            "input": {"query": query},
        }),
        json!({
            "type": "web_search_tool_result",
            "tool_use_id": tool_use_id,
            // Anthropic returns an *object* here, not a string: "On an error,
            // `content` is a single error object rather than a list of result
            // blocks." A bare string is a shape a typed client cannot read.
            "content": {
                "type": "web_search_tool_result_error",
                "error_code": search_error_code(error),
            },
        }),
    ]
}

// ---------------------------------------------------------------------------
// Auto mode checks (the safeguards reviewer)
// ---------------------------------------------------------------------------

/// The configured reviewer for the Auto mode check protocol: the route
/// turnpike re-invokes to classify a turn's pending `tool_use` blocks.
/// `None` — no `[safeguards] review_route` — means the feature is off and
/// every request keeps today's behavior.
pub struct SafeguardsReviewer {
    pub route_id: String,
    pub timeout: std::time::Duration,
}

/// Why a review did not evaluate the pending calls. `Unsupported` is a
/// configuration denial (no reviewer, or a review route that cannot serve);
/// `Error` is a runtime failure of an otherwise-valid setup.
enum ReviewDenial {
    Unsupported,
    Error,
}

/// Cap on the classifier reply turnpike will read.
const REVIEW_BODY_LIMIT: usize = 4 << 20;

/// The verdict envelope for one turn's pending calls: an empty `available`
/// map when nothing was pending (the field still rides), else the review's
/// results. The single home of the "never omit `safeguard_results`" branch.
async fn review_envelope(
    gw: &Arc<Gateway>,
    safeguards: &Value,
    transcript: &str,
    tool_uses: &[(String, Value)],
) -> Value {
    if tool_uses.is_empty() {
        return crate::safeguards::available_results(json!({}));
    }
    safeguards_review(gw, safeguards, transcript, tool_uses).await
}

/// Stamp `safeguard_results` onto an assembled Anthropic message response —
/// the single home of the stamping rule for both the bridged and the
/// passthrough path. Returns whether it stamped: a response that already
/// carries non-null native verdicts (a passthrough provider that ran the
/// review itself), or one that is not a message shape, is left untouched so
/// its bytes can be forwarded verbatim.
async fn stamp_review(
    gw: &Arc<Gateway>,
    safeguards: &Value,
    transcript: &str,
    response: &mut Value,
) -> bool {
    if response
        .get("safeguard_results")
        .is_some_and(|s| !s.is_null())
        || response.get("content").is_none()
    {
        return false;
    }
    let pending = crate::safeguards::pending_tool_uses(response);
    response["safeguard_results"] = review_envelope(gw, safeguards, transcript, &pending).await;
    true
}

/// Stamp `safeguard_results` onto a non-streaming bridged response.
///
/// Fail-soft by construction: every early return leaves the turn's 200 in
/// place, and a turn with no pending calls still gets an (empty) envelope —
/// once the client asked for a review, omitting the field is what flips its
/// session to the built-in fallback for good.
async fn stamp_nonstream_review(
    gw: &Arc<Gateway>,
    safeguards: &Option<Value>,
    transcript: &Option<String>,
    response: &mut Value,
) {
    let (Some(sg), Some(tr)) = (safeguards.as_ref(), transcript.as_deref()) else {
        return;
    };
    stamp_review(gw, sg, tr, response).await;
}

/// Run the Auto mode review for one turn's pending `tool_use` blocks.
///
/// A single attempt against the configured review route, bounded by its
/// `timeout_secs`. Every failure mode maps into the envelope the protocol
/// prescribes — `unsupported` for configuration denials, a per-id
/// `unavailable` for runtime ones — never a 5xx to the client, never an
/// omitted field.
async fn safeguards_review(
    gw: &Arc<Gateway>,
    safeguards: &Value,
    transcript: &str,
    tool_uses: &[(String, Value)],
) -> Value {
    let Some(reviewer) = gw.safeguards.as_ref() else {
        return crate::safeguards::unsupported_results();
    };
    let ids: Vec<String> = tool_uses.iter().map(|(id, _)| id.clone()).collect();
    let started = std::time::Instant::now();
    let outcome = match tokio::time::timeout(
        reviewer.timeout,
        classify_via_review_route(
            gw,
            &reviewer.route_id,
            safeguards,
            transcript,
            tool_uses,
            &ids,
        ),
    )
    .await
    {
        Err(_) => crate::safeguards::unavailable_results(&ids, "timeout"),
        Ok(Ok(verdicts)) => crate::safeguards::available_results(verdicts),
        Ok(Err(ReviewDenial::Unsupported)) => crate::safeguards::unsupported_results(),
        Ok(Err(ReviewDenial::Error)) => crate::safeguards::unavailable_results(&ids, "error"),
    };
    tracing::debug!(
        route = %reviewer.route_id,
        elapsed_ms = started.elapsed().as_millis() as u64,
        ids = ?ids,
        "safeguards review complete"
    );
    outcome
}

/// Send the classifier request to the review route and return the parsed
/// `tool_uses` verdict map.
///
/// A leaf send, deliberately not `attempt_target`/`bridge`: those stamp their
/// own safeguards reviews, so borrowing them here would make the review path
/// recursive. An Anthropic-spec review route gets the request directly,
/// through the same [`passthrough_request`] the spec-match path uses; an
/// OpenAI-spec one gets the existing translation (`request_to_openai` +
/// `send_openai_chat`). The only headers are `content-type: application/json`
/// plus the provider's own auth/extra headers — never the caller's
/// credentials — and there are no retries: a review is added latency on the
/// agent's turn, and the fail-soft envelope is cheaper than a second run.
async fn classify_via_review_route(
    gw: &Gateway,
    route_id: &str,
    safeguards: &Value,
    transcript: &str,
    tool_uses: &[(String, Value)],
    ids: &[String],
) -> Result<Value, ReviewDenial> {
    let resolved = match gw.config.resolve_route(route_id) {
        Ok(r) => r,
        Err(_) => return Err(ReviewDenial::Unsupported),
    };
    // The route's own selection policy picks the target: a review on a
    // peak-aware or load-balanced route must not blindly hit the chain head.
    let index = gw.select_index_at(&resolved, utc_peak_clock());
    let Some(target) = resolved.targets.get(index) else {
        return Err(ReviewDenial::Unsupported);
    };
    let key = match target.provider_cfg.api_key() {
        Ok(k) => k,
        // A key that cannot resolve is a config denial, like the route itself.
        Err(_) => return Err(ReviewDenial::Unsupported),
    };
    let request = crate::safeguards::classifier_request(
        &target.upstream_model,
        safeguards,
        transcript,
        tool_uses,
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );

    let upstream = if target.provider_cfg.spec.is_anthropic() {
        let req = match passthrough_request(
            gw,
            Family::Anthropic,
            target,
            &key,
            "/v1/messages",
            Some(&headers),
            request,
        ) {
            Ok(req) => req,
            Err(_) => return Err(ReviewDenial::Error),
        };
        match req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(error = %e, "safeguards review: transport failure");
                return Err(ReviewDenial::Error);
            }
        }
    } else {
        let openai = match crate::translate::request_to_openai(&request, &target.upstream_model) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "safeguards review: translation failed");
                return Err(ReviewDenial::Error);
            }
        };
        match send_openai_chat(gw, target, &key, &headers, &openai).await {
            Ok(r) => r,
            Err(_) => return Err(ReviewDenial::Error),
        }
    };

    // A 401 is a config denial (a key that cannot serve), not a transient
    // one — `unsupported` tells the client to stop asking for the session.
    if upstream.status() == StatusCode::UNAUTHORIZED {
        return Err(ReviewDenial::Unsupported);
    }
    if !upstream.status().is_success() {
        tracing::debug!(status = %upstream.status(), "safeguards review: upstream error");
        return Err(ReviewDenial::Error);
    }
    // Cap the reply while reading: a misbehaving review route must not be
    // able to buffer unbounded memory inside the review timeout.
    let mut body = Vec::new();
    let mut stream = Box::pin(upstream.bytes_stream());
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(_) => return Err(ReviewDenial::Error),
        };
        if body.len() + chunk.len() > REVIEW_BODY_LIMIT {
            return Err(ReviewDenial::Error);
        }
        body.extend_from_slice(&chunk);
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return Err(ReviewDenial::Error);
    };
    let reply = if target.provider_cfg.spec.is_anthropic() {
        crate::safeguards::response_text(&v)
    } else {
        // One reader for the OpenAI reply shape: translate to the Anthropic
        // envelope, then join its text blocks like an Anthropic reply.
        let translated = crate::translate::response_to_anthropic(
            &v,
            &target.upstream_model,
            &crate::translate::new_message_id(),
            &crate::translate::ResponseOptions::default(),
        );
        crate::safeguards::response_text(&translated)
    };
    Ok(crate::safeguards::parse_verdicts(&reply, ids))
}

// ---------------------------------------------------------------------------
// Auto mode checks: passthrough conditional injection
// ---------------------------------------------------------------------------

/// The client-facing status and headers of a raw upstream response: its own,
/// minus hop-by-hop framing and the now-stale `content-length` (a caller that
/// rewrites the body attaches its own).
fn passthrough_status_headers(upstream: &reqwest::Response) -> (StatusCode, HeaderMap) {
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    for (name, value) in upstream.headers() {
        if is_hop_by_hop(name) || name == axum::http::header::CONTENT_LENGTH {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.insert(n, v);
        }
    }
    (status, headers)
}

fn rebuilt_response(status: StatusCode, headers: HeaderMap, body: Body) -> Response {
    let mut res = Response::new(body);
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    res
}

/// Cap on one un-terminated SSE event the passthrough review transform will
/// buffer: a stream that never closes an event fails open to byte-forwarding
/// rather than growing the buffer without bound.
const SSE_EVENT_LIMIT: usize = 8 << 20;

/// Append the buffered remainder to `out` and stop parsing: every later byte
/// is forwarded raw.
fn flip_to_raw(out: &mut Vec<u8>, buf: &mut Vec<u8>, raw_mode: &mut bool) {
    out.extend_from_slice(buf);
    buf.clear();
    *raw_mode = true;
}

/// The passthrough half of the Auto mode reviewer: a spec-matched turn that
/// carried `safeguards` while `[safeguards] review_route` is configured.
///
/// Native verdicts win: a provider that ran the review itself answers with
/// `safeguard_results`, and the response is handed back byte-for-byte. A
/// provider that did not gets turnpike's review stamped in — one classifier
/// call through the review route, the same envelope the bridged path stamps.
/// Every parse trouble fails open to untouched byte-forwarding (the client's
/// own fallback). A body read that fails before any byte reached the client is
/// an ordinary retryable upstream failure, not a review failure.
async fn passthrough_review(
    gw: &Arc<Gateway>,
    upstream: reqwest::Response,
    payload: &Value,
) -> Attempt {
    let (status, headers) = passthrough_status_headers(&upstream);
    // The request's `stream` flag decides, with the upstream's content-type
    // as a fallback: a stream labeled with a missing or wrong content-type
    // must still take the SSE path (the JSON path would buffer the whole
    // turn), while a request that asked for no stream can only be SSE if the
    // upstream said so.
    let content_type = upstream
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase());
    let is_stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || content_type
            .as_deref()
            .is_some_and(|ct| ct.contains("text/event-stream"));
    if is_stream {
        return Attempt::Responded(passthrough_stream_review(
            gw.clone(),
            upstream,
            status,
            headers,
            payload.get("safeguards").cloned().unwrap_or(Value::Null),
            crate::safeguards::clip_transcript(payload),
        ));
    }
    let bytes = match upstream.bytes().await {
        Ok(b) => b,
        Err(e) => {
            // Nothing reached the client yet — an ordinary retryable upstream
            // failure (the same class as a transport error), eligible for
            // failover; not a review failure.
            tracing::warn!(error = %e, "passthrough review: body read failed");
            return Attempt::Retry(spec_error(
                Family::Anthropic,
                StatusCode::BAD_GATEWAY,
                format!("upstream body failed: {e}"),
            ));
        }
    };
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return Attempt::Responded(rebuilt_response(status, headers, Body::from(bytes)));
    };
    let native = v.get("safeguard_results").is_some_and(|s| !s.is_null());
    if !native && v.get("content").is_some() {
        let safeguards = payload.get("safeguards").cloned().unwrap_or(Value::Null);
        let transcript = crate::safeguards::clip_transcript(payload);
        stamp_review(gw, &safeguards, &transcript, &mut v).await;
        let body = serde_json::to_vec(&v).unwrap_or_else(|_| bytes.to_vec());
        return Attempt::Responded(rebuilt_response(status, headers, Body::from(body)));
    }
    Attempt::Responded(rebuilt_response(status, headers, Body::from(bytes)))
}

/// Scan `buf` for the first SSE event boundary — a blank line, in any of the
/// spec's line-ending spellings (`\n`, `\r\n`, `\r`, and their combinations).
/// Returns the index just past the boundary; `None` while the buffer holds
/// only a partial event.
fn find_sse_event_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < buf.len() {
        let after = match buf[i] {
            b'\n' => i + 1,
            b'\r' => {
                if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                    i + 2
                } else {
                    i + 1
                }
            }
            _ => {
                i += 1;
                continue;
            }
        };
        // A second line ending right here closes the event.
        if after < buf.len() {
            match buf[after] {
                b'\n' => return Some(after + 1),
                b'\r' => {
                    if after + 1 < buf.len() && buf[after + 1] == b'\n' {
                        return Some(after + 2);
                    }
                    if after + 1 < buf.len() {
                        return Some(after + 1);
                    }
                    // A trailing `\r` is a complete CR line ending; a `\n`
                    // arriving with the next chunk is just an empty line.
                    return Some(after + 1);
                }
                _ => {}
            }
        }
        i = after;
    }
    None
}

/// The streaming half of [`passthrough_review`]: forward an Anthropic SSE
/// stream event by event, collecting the message's `tool_use` blocks (ids,
/// names, re-joined argument fragments), and — unless the provider's own
/// `message_delta` already carries non-null `safeguard_results` — stamp
/// turnpike's review verdicts into the final `message_delta`'s delta before
/// it reaches the client.
///
/// Only that one frame is ever held, and only long enough to run the review;
/// every other event is forwarded as the exact bytes it arrived as. Events
/// other than the three the transform inspects are never JSON-parsed. On any
/// parse trouble the transform fails open: whatever is buffered is forwarded
/// raw and the rest of the stream passes through byte-for-byte.
fn passthrough_stream_review(
    gw: Arc<Gateway>,
    upstream: reqwest::Response,
    status: StatusCode,
    headers: HeaderMap,
    safeguards: Value,
    transcript: String,
) -> Response {
    let body = async_stream::stream! {
        let mut upstream = Box::pin(upstream.bytes_stream());
        let mut buf: Vec<u8> = Vec::new();
        let mut raw_mode = false;
        let mut stamped = false;
        // Content-block index → (id, name, joined input fragments, saw-delta).
        // The map keeps the classifier prompt's call order the content order.
        let mut tools: std::collections::BTreeMap<usize, (String, String, String, bool)> =
            std::collections::BTreeMap::new();

        while let Some(chunk) = futures_util::StreamExt::next(&mut upstream).await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(error = %e, "passthrough review: stream ended early");
                    if !buf.is_empty() {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(
                            &mut buf,
                        )));
                    }
                    // A broken upstream is a broken client body — the same
                    // abort the untouched passthrough stream would surface.
                    yield Err(std::io::Error::other(e));
                    return;
                }
            };
            if raw_mode {
                yield Ok::<Bytes, std::io::Error>(chunk);
                continue;
            }
            buf.extend_from_slice(&chunk);
            let mut out: Vec<u8> = Vec::new();
            while let Some(end) = find_sse_event_end(&buf) {
                let block: Vec<u8> = buf.drain(..end).collect();
                let Ok(text) = std::str::from_utf8(&block) else {
                    // Fail open: not UTF-8 we can read — forward raw.
                    out.extend_from_slice(&block);
                    flip_to_raw(&mut out, &mut buf, &mut raw_mode);
                    break;
                };
                let mut name: Option<&str> = None;
                for line in text.split('\n') {
                    let line = line.trim_end_matches('\r');
                    if let Some(rest) = line.strip_prefix("event:") {
                        let n = rest.trim();
                        if !n.is_empty() {
                            name = Some(n);
                        }
                        break;
                    }
                }
                // Only three frames carry anything the transform inspects;
                // the rest (text_delta, ping, message_stop, …) stream through
                // without a JSON parse. A frame with no `event:` line falls
                // back to its data's `type`, so it is parsed too.
                let inspected = matches!(
                    name,
                    None | Some("content_block_start" | "content_block_delta" | "message_delta")
                );
                if !inspected {
                    out.extend_from_slice(&block);
                    continue;
                }
                let mut data_lines: Vec<&str> = Vec::new();
                for line in text.split('\n') {
                    let line = line.trim_end_matches('\r');
                    if let Some(rest) = line.strip_prefix("data:") {
                        data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                    }
                }
                if data_lines.is_empty() {
                    // A comment or bare event line is forwarded as-is.
                    out.extend_from_slice(&block);
                    continue;
                }
                let data_str = data_lines.join("\n");
                if data_str.trim() == "[DONE]" {
                    out.extend_from_slice(&block);
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&data_str) else {
                    // Fail open: an unreadable event leaves the rest of the
                    // stream byte-forwarded — the client's own fallback path.
                    out.extend_from_slice(&block);
                    flip_to_raw(&mut out, &mut buf, &mut raw_mode);
                    break;
                };
                let event_type = v
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(name.unwrap_or(""))
                    .to_string();
                match event_type.as_str() {
                    "content_block_start" => {
                        if v.pointer("/content_block/type").and_then(Value::as_str)
                            == Some("tool_use")
                        {
                            if let Some(id) = v.pointer("/content_block/id").and_then(Value::as_str)
                            {
                                // A missing index falls back to the next slot;
                                // an id is required — verdicts are keyed by it.
                                let index = v
                                    .get("index")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(tools.len() as u64)
                                    as usize;
                                let tool_name = v
                                    .pointer("/content_block/name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                // Some compatible providers carry the complete
                                // input on the start block (no deltas); seed
                                // with it so the classifier judges the real call.
                                let seed = v
                                    .pointer("/content_block/input")
                                    .filter(|i| i.as_object().is_some_and(|m| !m.is_empty()))
                                    .map(Value::to_string)
                                    .unwrap_or_default();
                                tools.insert(index, (id.to_string(), tool_name, seed, false));
                            }
                        }
                        out.extend_from_slice(&block);
                    }
                    "content_block_delta" => {
                        if v.pointer("/delta/type").and_then(Value::as_str)
                            == Some("input_json_delta")
                        {
                            if let (Some(index), Some(fragment)) = (
                                v.get("index").and_then(Value::as_u64),
                                v.pointer("/delta/partial_json")
                                    .and_then(Value::as_str),
                            ) {
                                if let Some(t) = tools.get_mut(&(index as usize)) {
                                    if !t.3 {
                                        // A first delta supersedes a seeded
                                        // complete input rather than being
                                        // appended to it — a provider sending
                                        // both would otherwise yield non-JSON
                                        // to the classifier.
                                        t.2.clear();
                                        t.3 = true;
                                    }
                                    t.2.push_str(fragment);
                                }
                            }
                        }
                        out.extend_from_slice(&block);
                    }
                    "message_delta" if !stamped => {
                        let native = v
                            .pointer("/delta/safeguard_results")
                            .is_some_and(|s| !s.is_null());
                        let delta_is_object = v.get("delta").is_some_and(Value::is_object);
                        let delta_is_null = v.get("delta").is_none_or(Value::is_null);
                        if native || (!delta_is_object && !delta_is_null) {
                            // Native verdicts (or a frame we cannot stamp):
                            // forward it and everything after it untouched.
                            out.extend_from_slice(&block);
                            flip_to_raw(&mut out, &mut buf, &mut raw_mode);
                            break;
                        }
                        // Flush what came before the review so the client sees
                        // the turn as it streamed, not after the wait.
                        if !out.is_empty() {
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(
                                &mut out,
                            )));
                        }
                        let tool_uses: Vec<(String, Value)> = tools
                            .iter()
                            .map(|(_, (id, tool_name, args, _))| {
                                (
                                    id.clone(),
                                    crate::safeguards::tool_use_block(id, tool_name, args),
                                )
                            })
                            .collect();
                        let envelope =
                            review_envelope(&gw, &safeguards, &transcript, &tool_uses).await;
                        let mut modified = v;
                        if delta_is_object {
                            modified["delta"]["safeguard_results"] = envelope;
                        } else {
                            // A null or missing delta is still stampable — the
                            // frame must carry the review's verdicts.
                            modified["delta"] = json!({"safeguard_results": envelope});
                        }
                        let out_name = name.unwrap_or("message_delta");
                        out.extend_from_slice(
                            crate::translate::format_sse(out_name, &modified).as_bytes(),
                        );
                        stamped = true;
                    }
                    _ => out.extend_from_slice(&block),
                }
            }
            if !raw_mode && buf.len() > SSE_EVENT_LIMIT {
                // A frame that never terminates: fail open rather than
                // buffer without bound.
                flip_to_raw(&mut out, &mut buf, &mut raw_mode);
            }
            if !out.is_empty() {
                yield Ok::<Bytes, std::io::Error>(Bytes::from(out));
            }
        }
        if !buf.is_empty() {
            yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(&mut buf)));
        }
    };

    rebuilt_response(status, headers, Body::from_stream(body))
}

/// Wrap the upstream OpenAI SSE stream in the Anthropic SSE grammar.
///
/// When the client request carried `safeguards` and a review route is
/// configured (`review_mode`), the terminating `message_delta` waits for the
/// review so its `safeguard_results` can ride the delta. Any other stream
/// forwards exactly as the converter renders it.
fn bridged_stream_response(
    gw: Arc<Gateway>,
    upstream: reqwest::Response,
    requested_model: String,
    input_estimate: u64,
    opts: crate::translate::ResponseOptions,
    safeguards: Option<Value>,
    transcript: Option<String>,
) -> Response {
    let id = crate::translate::new_message_id();
    // Built before the stream block so the converter — not a borrow of `opts` —
    // is what gets moved in. The body must be `'static`.
    let review_mode = safeguards.is_some();
    let converter =
        crate::translate::stream::StreamConverter::new(id, requested_model, input_estimate)
            .with_options(&opts)
            .defer_finish(review_mode)
            .capture_tool_uses(review_mode);
    let body = async_stream::stream! {
        let mut converter = converter;
        let mut upstream = Box::pin(upstream.bytes_stream());
        let mut buf: Vec<u8> = Vec::new();
        let mut out = String::new();
        // In review mode the [DONE] marker only records that the upstream
        // finished — the common tail below runs the review and emits the
        // stamped terminating events.
        let mut upstream_done = false;

        while let Some(chunk) = futures_util::StreamExt::next(&mut upstream).await {
            match chunk {
                Ok(bytes) => {
                    buf.extend_from_slice(&bytes);
                    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        let line = String::from_utf8_lossy(&buf[..=pos]).into_owned();
                        buf.drain(..=pos);
                        let line = line.trim_end_matches(['\r', '\n']);
                        let Some(payload) = line.strip_prefix("data:") else {
                            continue;
                        };
                        let payload = payload.trim();
                        if payload == "[DONE]" {
                            if !review_mode {
                                out += &converter.finish();
                                yield Ok::<Bytes, std::io::Error>(Bytes::from(std::mem::take(
                                    &mut out,
                                )));
                                return;
                            }
                            upstream_done = true;
                            break;
                        }
                        match serde_json::from_str::<Value>(payload) {
                            Ok(v) => {
                                for event in converter.process(&v) {
                                    out += &crate::translate::format_sse(&event.name, &event.data);
                                }
                            }
                            Err(e) => tracing::debug!(%e, "bridge: non-JSON SSE payload ignored"),
                        }
                    }
                    if !out.is_empty() {
                        yield Ok(Bytes::from(std::mem::take(&mut out)));
                    }
                    // A terminal error event already went out; nothing — not
                    // `finish`, not the review, not the remaining upstream
                    // bytes — may follow.
                    if converter.errored() {
                        return;
                    }
                    if upstream_done {
                        break;
                    }
                }
                Err(e) => {
                    // In review mode the upstream's `finish_reason` already
                    // delivered the whole iteration; a transport failure after
                    // that is end-of-stream, not a failed turn — fall through
                    // to the review tail instead of emitting an error event
                    // that would drop `safeguard_results`.
                    if converter.awaiting_finish() {
                        break;
                    }
                    // The stream is committed — status 200, SSE — so a
                    // transport failure mid-body cannot change the status
                    // (aborting truncates the body instead). The terminal
                    // error event is the only honest grammar left.
                    for event in
                        converter.error_event("api_error", &format!("upstream stream failed: {e}"))
                    {
                        out += &crate::translate::format_sse(&event.name, &event.data);
                    }
                    if !out.is_empty() {
                        yield Ok(Bytes::from(std::mem::take(&mut out)));
                    }
                    return;
                }
            }
        }

        if !converter.errored() {
            if review_mode {
                let tool_uses = converter.emitted_tool_uses();
                let (stop, usage) = converter.end_iteration();
                let usage = if usage.is_null() {
                    json!({"input_tokens": input_estimate, "output_tokens": 0})
                } else {
                    usage
                };
                let sg = safeguards.as_ref().expect("review_mode implies safeguards");
                let tr = transcript.as_deref().expect("review_mode implies transcript");
                converter.set_safeguard_results(review_envelope(&gw, sg, tr, &tool_uses).await);
                let tail = converter
                    .finish_message(&stop.unwrap_or_else(|| "end_turn".into()), &usage);
                if !tail.is_empty() {
                    yield Ok(Bytes::from(tail));
                }
            } else {
                let tail = converter.finish();
                if !tail.is_empty() {
                    yield Ok(Bytes::from(tail));
                }
            }
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body))
        .unwrap_or_else(|e| {
            anthropic_error(StatusCode::BAD_GATEWAY, format!("stream setup failed: {e}"))
        })
}

fn spec_of(s: crate::config::Spec) -> Family {
    match s {
        crate::config::Spec::Anthropic => Family::Anthropic,
        crate::config::Spec::Openai | crate::config::Spec::OpenaiCompatible => Family::OpenAI,
    }
}

/// Stream the upstream response straight back to the client, copying headers
/// minus hop-by-hop framing.
async fn turnpike_response(upstream: reqwest::Response) -> Response {
    let (status, headers) = passthrough_status_headers(&upstream);
    rebuilt_response(status, headers, Body::from_stream(upstream.bytes_stream()))
}

/// Loopback + origin guards, mirroring Ollama's gateway security posture.
fn guard(headers: &HeaderMap) -> Option<Response> {
    if headers.contains_key(axum::http::header::ORIGIN) {
        // Claude clients are native HTTP clients, not browsers; an Origin
        // header means something is trying to use this loopback gateway via
        // CORS, which the gateway never permits.
        return Some(anthropic_error(
            StatusCode::FORBIDDEN,
            "forbidden: browser-origin requests are not allowed on the turnpike gateway",
        ));
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    if !is_loopback_host(host) {
        return Some(anthropic_error(
            StatusCode::FORBIDDEN,
            "forbidden: turnpike gateway only accepts loopback connections",
        ));
    }
    None
}

fn is_loopback_host(host: &str) -> bool {
    // Handle bracketed IPv6 ([::1]:8710) and plain host[:port] forms.
    let bare = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((v6, _)) => v6,
            None => rest,
        }
    } else {
        host.split(':').next().unwrap_or(host)
    };
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_hop_by_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP
        .iter()
        .any(|h| name.as_str().eq_ignore_ascii_case(h))
}

/// Strip client credentials, hop-by-hop framing, and content negotiation.
/// accept-encoding in particular: turnpike's reqwest decompresses only what *it*
/// negotiates, so a forwarded accept-encoding could make the upstream return
/// compressed bytes turnpike can't decode, breaking the bridge's JSON/SSE
/// parsing. Keep protocol headers (anthropic-version, content-type, etc.).
fn filtered_request_headers(headers: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
    let skip = |n: &HeaderName| {
        is_hop_by_hop(n)
            || matches!(
                n.as_str(),
                "host"
                    | "content-length"
                    | "authorization"
                    | "x-api-key"
                    | "cookie"
                    | "expect"
                    | "accept-encoding"
            )
    };
    headers
        .iter()
        .filter(|(n, _)| !skip(n))
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect()
}

/// Static per-provider headers from config (`extra_headers`), skipping any
/// pair whose name or value is not valid header syntax.
pub(crate) fn provider_extra_headers(
    cfg: &crate::config::ProviderCfg,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    for (name, value) in cfg.extra_header_pairs() {
        match (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            (Ok(n), Ok(v)) => out.push((n, v)),
            _ => tracing::warn!(header = %name, "ignoring invalid extra header in provider config"),
        }
    }
    out
}

pub(crate) fn inject_auth(
    req: reqwest::RequestBuilder,
    spec: crate::config::Spec,
    key: &str,
) -> reqwest::RequestBuilder {
    match spec {
        crate::config::Spec::Anthropic => {
            // Anthropic transport: x-api-key (+ a version if the client omitted it).
            req.header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
        }
        crate::config::Spec::Openai | crate::config::Spec::OpenaiCompatible => {
            req.header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
        }
    }
}

// ---------------------------------------------------------------------------
// Error shapes
// ---------------------------------------------------------------------------

/// The Anthropic error `type` for an HTTP status. Shared by `anthropic_error`
/// and the terminal error events, because both report the same taxonomy:
/// `500..=599 → api_error` and `529 → overloaded_error` are Anthropic's own
/// meanings; `invalid_request_error` is what remains for the client-side and
/// unmappable cases.
fn anthropic_error_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        500..=599 => "api_error",
        _ => "invalid_request_error",
    }
}

fn anthropic_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let etype = anthropic_error_type(status);
    (
        status,
        Json(json!({
            "type": "error",
            "error": { "type": etype, "message": msg.into() },
        })),
    )
        .into_response()
}

fn openai_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let etype = match status.as_u16() {
        401 => "authentication_error",
        404 => "invalid_request_error",
        _ => "invalid_request_error",
    };
    (
        status,
        Json(json!({
            "error": { "message": msg.into(), "type": etype, "param": null, "code": null },
        })),
    )
        .into_response()
}

fn spec_error(family: Family, status: StatusCode, msg: impl Into<String>) -> Response {
    match family {
        Family::Anthropic => anthropic_error(status, msg),
        Family::OpenAI => openai_error(status, msg),
    }
}

/// Emit a resolve failure in the client's wire shape.
///
/// `NoEnabledTarget` is always a 503, whatever status the caller passed: the
/// route exists, so 404 ("unknown model") misdescribes it. Centralizing that
/// here is what keeps `/v1/messages` and `/v1/messages/count_tokens` agreeing
/// on the same all-disabled route instead of answering 503 and 404.
fn resolve_error(status: StatusCode, e: &ResolveError, family: Family) -> Response {
    let status = match e {
        ResolveError::NoEnabledTarget(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => status,
    };
    spec_error(family, status, e.to_string())
}

// ---------------------------------------------------------------------------
// Token estimation
// ---------------------------------------------------------------------------

/// Rough estimate (~4 chars/token) over every string in system/messages/tools,
/// mirroring the spirit of Ollama's EstimateCountTokens.
///
/// `tools` is walked because Anthropic's `count_tokens` counts tool
/// definitions, and a Claude Code request is dominated by its tool list — the
/// estimate was worst exactly where it mattered most.
pub fn estimate_tokens(payload: &Value) -> u64 {
    let mut chars = 0u64;
    if let Some(system) = payload.get("system") {
        collect_strings(system, &mut |s| chars += s.chars().count() as u64);
    }
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        collect_strings(&Value::Array(messages.clone()), &mut |s| {
            chars += s.chars().count() as u64
        });
    }
    if let Some(tools) = payload.get("tools") {
        collect_strings(tools, &mut |s| chars += s.chars().count() as u64);
    }
    chars / 4
}

fn collect_strings(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|i| collect_strings(i, f)),
        Value::Object(map) => {
            // A base64 image's payload is not text: its length is unrelated to
            // the token count, and walking it inflated the estimate by roughly
            // four characters per token of base64. Skipped rather than replaced
            // with an invented per-image constant, so image tokens are
            // consequently under-counted (see docs/anthropic-compat.md).
            let base64_source = map.get("type").and_then(Value::as_str) == Some("base64");
            for (k, val) in map {
                if k == "type" || k == "id" || k == "name" {
                    continue;
                }
                if base64_source && k == "data" {
                    continue;
                }
                collect_strings(val, f);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn config() -> Arc<Config> {
        Arc::new(
            toml::from_str(
                r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen]
spec = "anthropic"
base_url = "http://127.0.0.1:59999"
api_key = "test-key"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"
display_name = "Sonnet 5"
"#,
            )
            .unwrap(),
        )
    }

    #[test]
    fn filtered_request_headers_drop_content_negotiation_and_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("accept-encoding", "gzip, br".parse().unwrap());
        headers.insert("authorization", "Bearer client".parse().unwrap());
        headers.insert("x-api-key", "client".parse().unwrap());
        headers.insert("anthropic-version", "2023-06-01".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        let kept: Vec<String> = filtered_request_headers(&headers)
            .into_iter()
            .map(|(n, _)| n.to_string())
            .collect();
        assert!(!kept.iter().any(|n| n == "accept-encoding"));
        assert!(!kept.iter().any(|n| n == "authorization"));
        assert!(!kept.iter().any(|n| n == "x-api-key"));
        assert!(kept.iter().any(|n| n == "anthropic-version"));
        assert!(kept.iter().any(|n| n == "content-type"));
    }

    #[test]
    fn loopback_host_check() {
        assert!(is_loopback_host("127.0.0.1:8710"));
        assert!(is_loopback_host("localhost:8710"));
        assert!(is_loopback_host("[::1]:8710"));
        assert!(!is_loopback_host("example.com:8710"));
        assert!(!is_loopback_host("192.168.1.5:8710"));
    }

    #[test]
    fn token_estimate_sane() {
        let payload = json!({
            "system": "You are a helpful assistant.",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello world"}]}]
        });
        let tokens = estimate_tokens(&payload);
        assert!(tokens > 0 && tokens < 100);
    }

    #[test]
    fn token_estimate_counts_tools() {
        // Anthropic's count_tokens counts tool definitions, and a Claude Code
        // request is dominated by its tool list — the estimate was worst
        // exactly where it mattered most.
        let base = json!({"messages": [{"role": "user", "content": "hi"}]});
        let big_tools: Vec<Value> = (0..20)
            .map(|i| {
                json!({
                    "name": format!("tool_{i}"),
                    "description": "A tool ".repeat(200),
                    "input_schema": {"type": "object", "properties": {"a": {"type": "string"}}},
                })
            })
            .collect();
        let mut with_tools = base.clone();
        with_tools["tools"] = Value::Array(big_tools);
        assert!(
            estimate_tokens(&with_tools) > estimate_tokens(&base),
            "base={} with_tools={}",
            estimate_tokens(&base),
            estimate_tokens(&with_tools)
        );
    }

    #[test]
    fn token_estimate_skips_base64_image_payload() {
        // base64 length is unrelated to token count; walking it inflated the
        // estimate by roughly four characters per token of base64. Image
        // tokens are consequently under-counted rather than over-counted —
        // see docs/anthropic-compat.md.
        let payload = json!({
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "describe this"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": "A".repeat(40_000)}},
            ]}]
        });
        assert!(
            estimate_tokens(&payload) < 100,
            "got {}",
            estimate_tokens(&payload)
        );
    }

    #[tokio::test]
    async fn unknown_model_returns_anthropic_error() {
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"nope","max_tokens":1,"messages":[]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "not_found_error");
    }

    #[tokio::test]
    async fn count_tokens_unknown_model_is_404() {
        // The same unknown id must not be `not_found_error` on /v1/messages
        // and `invalid_request_error` here: a client branching on the error
        // type would read one name as missing and the other as malformed.
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages/count_tokens")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"model":"nope","messages":[]}"#))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["type"], "not_found_error");
    }

    #[tokio::test]
    async fn origin_is_rejected() {
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header("host", "127.0.0.1:8710")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn models_catalog_shape() {
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header("host", "127.0.0.1:8710")
            .body(Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["data"][0]["type"], "model");
        assert_eq!(v["data"][0]["id"], "claude-sonnet-5");
        assert_eq!(v["has_more"], false);

        // Anthropic's ModelInfo shape: the context window and the capability
        // map. This route declares no `context_tokens`, so the window is
        // `null` rather than the *output* cap in `max_tokens`.
        assert!(v["data"][0].get("max_input_tokens").is_some());
        assert_eq!(v["data"][0]["max_input_tokens"], Value::Null);
        assert_eq!(v["data"][0]["line"], Value::Null);
        let caps = &v["data"][0]["capabilities"];
        // "Keys are always present for all known capabilities."
        for key in [
            "batch",
            "citations",
            "code_execution",
            "context_management",
            "effort",
            "image_input",
            "pdf_input",
            "server_tools",
            "structured_outputs",
            "thinking",
        ] {
            assert!(caps.get(key).is_some(), "capabilities.{key} missing");
        }
        // Honest values: this gateway has no search provider configured.
        assert_eq!(caps["batch"]["supported"], false);
        assert_eq!(caps["image_input"]["supported"], true);
        assert_eq!(caps["server_tools"]["supported"], false);
        assert_eq!(caps["server_tools"]["web_search"]["supported"], false);
        assert_eq!(caps["context_management"]["compact_20260112"], Value::Null);
    }

    #[tokio::test]
    async fn model_by_id_returns_the_bare_model_object() {
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models/claude-sonnet-5")
            .header("host", "127.0.0.1:8710")
            .body(Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        // Anthropic returns the ModelInfo object here, not the list envelope.
        assert_eq!(v["type"], "model");
        assert_eq!(v["id"], "claude-sonnet-5");
        assert!(v.get("data").is_none(), "retrieve is not the list envelope");
    }

    #[tokio::test]
    async fn model_by_id_unknown_is_404() {
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models/no-such-model")
            .header("host", "127.0.0.1:8710")
            .body(Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["type"], "not_found_error");
    }

    #[tokio::test]
    async fn batches_path_is_a_shaped_404() {
        // The path used to map to the Messages handler, so a batch envelope was
        // decoded as a Messages body and refused with a confusing
        // `400 "model is required"`. The Message Batches API is unimplemented
        // and the error now says so.
        let gw = Arc::new(Gateway::new(config()));
        let res = router(gw);
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages/batches")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"requests":[{"custom_id":"r1","params":{"model":"claude-sonnet-5","max_tokens":16,"messages":[]}}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "not_found_error");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("Batches"),
            "message should name the API: {}",
            v["error"]["message"]
        );
    }

    #[tokio::test]
    async fn forwards_with_rewritten_model_and_injected_auth() {
        // Stub upstream that records what it received.
        let received: Arc<tokio::sync::Mutex<Option<Value>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let seen_key: Arc<tokio::sync::Mutex<Option<String>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let seen_session: Arc<tokio::sync::Mutex<Option<String>>> =
            Arc::new(tokio::sync::Mutex::new(None));
        let rx_session = seen_session.clone();

        let rx_model = received.clone();
        let rx_key = seen_key.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/messages",
                post(|headers: HeaderMap, body: Bytes| async move {
                    *rx_key.lock().await = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    *rx_session.lock().await = headers
                        .get("x-opencode-session")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    *rx_model.lock().await = Some(v);
                    Json(json!({"id":"msg_1","type":"message","role":"assistant",
                                "content":[{"type":"text","text":"ok"}],
                                "model":"claude-sonnet-4-5","stop_reason":"end_turn",
                                "usage":{"input_tokens":1,"output_tokens":1}}))
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        // Config pointed at the stub.
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen]
spec = "anthropic"
base_url = "http://{addr}"
api_key = "upstream-secret"

[providers.zen.extra_headers]
"x-opencode-session" = "sess-42"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let gw = Arc::new(Gateway::new(Arc::new(cfg)));
        let res = router(gw);

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .header("authorization", "Bearer client-placeholder")
            .header("anthropic-version", "2023-06-01")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                    "messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let model = received.lock().await.take().expect("stub received body");
        assert_eq!(model["model"], "claude-sonnet-4-5"); // remapped
        assert_eq!(model["messages"][0]["role"], "user"); // passthrough preserved
        let key = seen_key.lock().await.take().expect("stub saw key");
        assert_eq!(key, "upstream-secret"); // client placeholder replaced
        let session = seen_session
            .lock()
            .await
            .take()
            .expect("stub saw extra header");
        assert_eq!(session, "sess-42"); // provider extra_headers injected
    }

    #[tokio::test]
    async fn bridges_anthropic_client_to_openai_upstream_non_streaming() {
        // Stub OpenAI chat-completions upstream: records what it got, replies
        // in OpenAI shape.
        let seen: Arc<tokio::sync::Mutex<Option<Value>>> = Arc::new(tokio::sync::Mutex::new(None));
        let rx = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(
                        headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok()),
                        Some("Bearer upstream-secret")
                    );
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    *rx.lock().await = Some(v);
                    Json(json!({
                        "id": "chatcmpl-7", "object": "chat.completion", "model": "deepseek-v4-flash",
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "Paris is 18C."}}],
                        "usage": {"prompt_tokens": 9, "completion_tokens": 4}
                    }))
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "upstream-secret"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let gw = Arc::new(Gateway::new(Arc::new(cfg)));
        let res = router(gw);

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .header("authorization", "Bearer turnpike")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                    "system":"Be terse.",
                    "messages":[{"role":"user","content":[{"type":"text","text":"Paris?"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();

        // Client sees an Anthropic message…
        assert_eq!(v["type"], "message");
        assert_eq!(v["model"], "claude-sonnet-5");
        assert_eq!(v["content"][0]["type"], "text");
        assert_eq!(v["content"][0]["text"], "Paris is 18C.");
        assert_eq!(v["stop_reason"], "end_turn");
        assert_eq!(v["usage"]["input_tokens"], 9);

        // …and the upstream received an OpenAI request.
        let openai = seen.lock().await.take().expect("stub received");
        assert_eq!(openai["model"], "deepseek-v4-flash");
        assert_eq!(openai["messages"][0]["role"], "system");
        assert_eq!(openai["messages"][0]["content"], "Be terse.");
        assert_eq!(openai["stream"], false);
    }

    #[tokio::test]
    async fn bridges_anthropic_client_to_openai_streaming() {
        // Stub that answers with OpenAI SSE chunks, including fragmented
        // tool-call arguments.
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    let body = format!(
                        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\n",
                        json!({"id":"c1","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}),
                        json!({"id":"c1","choices":[{"index":0,"delta":{"reasoning_content":"hmm"},"finish_reason":null}]}),
                        json!({"id":"c1","choices":[{"index":0,"delta":{"content":"Pa"},"finish_reason":null}]}),
                        json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":"}}]},"finish_reason":null}]}),
                        json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"Paris\"}"}}]},"finish_reason":null}]})
                    );
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(format!(
                            "{body}data: {}\n\ndata: [DONE]\n\n",
                            json!({"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":8,"completion_tokens":3}})
                        )))
                        .unwrap()
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let gw = Arc::new(Gateway::new(Arc::new(cfg)));
        let res = router(gw);

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                // Thinking has to be *requested* for a thinking block to be
                // part of the response: the upstream returns reasoning_content
                // on nearly every call, and the bridge now gates on the request.
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":true,
                    "thinking":{"type":"enabled"},
                    "messages":[{"role":"user","content":[{"type":"text","text":"Paris?"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();

        // The full Anthropic event grammar, in order.
        let events: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("event: "))
            .map(|l| &l[7..])
            .collect();
        assert_eq!(
            events,
            vec![
                "message_start",
                "content_block_start", // thinking
                "content_block_delta", // thinking_delta
                "content_block_delta", // signature_delta, before the block closes
                "content_block_stop",
                "content_block_start", // text
                "content_block_delta", // text_delta "Pa"
                "content_block_stop",
                "content_block_start", // tool_use
                "content_block_delta", // input_json_delta fragment
                "content_block_delta", // input_json_delta fragment
                "content_block_stop",
                "message_delta",
                "message_stop",
            ]
        );
        // Anthropic completes a thinking block with a signature_delta; the
        // bridge has no real signature, so it emits a clearly synthetic one.
        assert!(text.contains("\"type\":\"signature_delta\""));
        assert!(text.contains("\"thinking_delta\""));
        assert!(text.contains("\"partial_json\":\"{\\\"city\\\":"));
        assert!(text.contains("\"partial_json\":\"\\\"Paris\\\"}\""));
        assert!(text.contains("\"stop_reason\":\"tool_use\""));
        assert!(!text.contains("\"output_tokens\":8"));
        assert!(text.contains("\"input_tokens\":")); // estimated at start, real usage in message_delta
    }

    #[tokio::test]
    async fn an_in_band_upstream_error_ends_the_client_stream_at_the_error_event() {
        // Ollama efabf6bc: an upstream runner can carry its failure in-band —
        // a data chunk with an `error` field — after content is already on the
        // wire. Swallowed, the stream ends with a message_stop that reports
        // success; aborted (yield Err), the body truncates and the client sees
        // a network fault. The grammar that survives both: the terminal error
        // event, and nothing after it.
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    // Content first (blocks on the wire — the stream is
                    // committed), then the in-band error, then a normal
                    // completion the error must preempt.
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(format!(
                            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\n",
                            json!({"id":"c1","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}),
                            json!({"id":"c1","choices":[{"index":0,"delta":{"content":"Pa"},"finish_reason":null}]}),
                            json!({"error": "model runner has unexpectedly stopped"}),
                            json!({"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":8,"completion_tokens":3}})
                        )))
                        .unwrap()
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let gw = Arc::new(Gateway::new(Arc::new(cfg)));
        let res = router(gw);

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":true,
                    "messages":[{"role":"user","content":[{"type":"text","text":"Paris?"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();

        let events: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("event: "))
            .map(|l| &l[7..])
            .collect();
        // Partial text survived, the error terminated, and the error is the
        // last event — no message_delta, no message_stop after it.
        assert!(text.contains(r#""text_delta""#));
        assert!(text.contains("Pa"));
        assert_eq!(events.last().copied(), Some("error"));
        assert!(!events.contains(&"message_stop"), "events: {events:?}");
        let error_data = text
            .lines()
            .rev()
            .find(|l| l.starts_with("data: "))
            .map(|l| serde_json::from_str::<Value>(&l[6..]).unwrap())
            .unwrap();
        assert_eq!(error_data["type"], "error");
        assert_eq!(error_data["error"]["type"], "api_error");
        assert_eq!(
            error_data["error"]["message"],
            "model runner has unexpectedly stopped"
        );
    }

    struct MockSearch;
    #[async_trait::async_trait]
    impl crate::search::SearchProvider for MockSearch {
        async fn search(
            &self,
            query: &str,
        ) -> Result<Vec<crate::search::SearchResult>, crate::search::SearchError> {
            Ok(vec![crate::search::SearchResult {
                url: format!("https://example.com/?q={query}"),
                title: "Example result".into(),
                content: format!("About {query}."),
            }])
        }
    }

    #[tokio::test]
    async fn search_calls_with_no_query_are_answered_with_an_error_result() {
        // A length-truncated or garbled call must not run a real search on
        // `""`; it gets an error result block and a tool message instead.
        struct CountingSearch(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait::async_trait]
        impl crate::search::SearchProvider for CountingSearch {
            async fn search(
                &self,
                _query: &str,
            ) -> Result<Vec<crate::search::SearchResult>, crate::search::SearchError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Vec::new())
            }
        }
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let search =
            crate::search::SearchManager::new(Some(Box::new(CountingSearch(runs.clone()))));
        let call = json!({"id": "call_ws", "type": "function",
            "function": {"name": "web_search", "arguments": "{\"query\":\"rust la"}});
        let (trace, messages) = execute_search_calls(&search, &[call], 0).await;
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0);
        let result = trace
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("web_search_tool_result"))
            .expect("error result block emitted");
        assert_eq!(result["content"]["type"], "web_search_tool_result_error");
        assert_eq!(messages[0]["role"], "tool");
        assert_eq!(messages[0]["tool_call_id"], "call_ws");
    }

    #[tokio::test]
    async fn search_middleware_executes_tool_calls_and_loops() {
        // Upstream: first call returns a web_search tool call, second call
        // (with the tool result in history) returns the final answer.
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rx = seen.clone();
        // The live loop streams every iteration upstream, so the stub speaks
        // SSE: the first call asks for a search, the second — with the tool
        // result in history — answers.
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|body: Bytes| async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    rx.lock().await.push(v.clone());
                    let n_calls = rx.lock().await.len();
                    let sse = if n_calls == 1 {
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({"id":"c1","choices":[{"index":0,"finish_reason":null,
                                "delta":{"tool_calls":[{"index":0,"id":"call_ws",
                                    "type":"function","function":{"name":"web_search",
                                        "arguments":"{\"query\":\"rust gateway\"}"}}]}}]}),
                            json!({"id":"c1","choices":[{"index":0,"delta":{},
                                "finish_reason":"tool_calls"}],
                                "usage":{"prompt_tokens":10,"completion_tokens":5}})
                        )
                    } else {
                        // OpenAI requires `type` on a tool call, and the live
                        // loop replays the *streamed* call as the assistant
                        // turn. A call assembled without it is rejected by a
                        // real upstream, so the stub rejects it too — otherwise
                        // the loop's second iteration looks healthy against a
                        // stub that accepts anything.
                        let malformed = v
                            .get("messages")
                            .and_then(Value::as_array)
                            .map(|msgs| {
                                msgs.iter()
                                    .filter_map(|m| m.get("tool_calls").and_then(Value::as_array))
                                    .flatten()
                                    .any(|c| {
                                        c.get("type").and_then(Value::as_str) != Some("function")
                                    })
                            })
                            .unwrap_or(false);
                        if malformed {
                            return axum::response::Response::builder()
                                .status(400)
                                .header("content-type", "application/json")
                                .body(Body::from(
                                    r#"{"error":{"message":"tool_calls[0].type: field required"}}"#,
                                ))
                                .unwrap();
                        }
                        format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({"id":"c2","choices":[{"index":0,"finish_reason":null,
                                "delta":{"content":"Found it."}}]}),
                            json!({"id":"c2","choices":[{"index":0,"delta":{},
                                "finish_reason":"stop"}],
                                "usage":{"prompt_tokens":20,"completion_tokens":3}})
                        )
                    };
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", "text/event-stream")
                        .body(Body::from(sse))
                        .unwrap()
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"

[search]
provider = "exa"
api_key = "test-key"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let mut gw = Gateway::new(Arc::new(cfg));
        gw.search = Some(Arc::new(crate::search::SearchManager::new(Some(Box::new(
            MockSearch,
        )))));
        let res = router(Arc::new(gw));

        // Client declares Anthropic's web_search server tool and pins
        // tool_choice to it — the exact shape that made reasoning-mode
        // upstreams 400 ("Thinking mode does not support this tool_choice") —
        // and asks to stream.
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":true,
                    "tools":[{"type":"web_search_20250305","name":"web_search"}],
                    "tool_choice":{"type":"tool","name":"web_search"},
                    "messages":[{"role":"user","content":[{"type":"text","text":"search for turnpike"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();

        // Streamed Anthropic grammar with the search trace inline.
        assert!(text.contains("\"type\":\"server_tool_use\""));
        assert!(text.contains("\"name\":\"web_search\""));
        // The query arrives inside input_json_delta, so quotes are escaped.
        assert!(text.contains(r#"\"query\":\"rust gateway\""#));
        assert!(text.contains("\"type\":\"web_search_tool_result\""));
        assert!(text.contains("https://example.com"));
        assert!(text.contains("text_delta"));
        assert!(text.contains("Found it."));
        assert!(text.contains("message_stop"));

        // Upstream saw exactly two calls; the second carried the tool result.
        let calls = seen.lock().await;
        assert_eq!(calls.len(), 2);
        // The pinned web_search choice was relaxed *before* iteration 0 — a
        // forced choice both 400s on reasoning-mode upstreams and would
        // re-force a search on every later iteration.
        assert_eq!(calls[0]["tool_choice"], "auto");
        assert_eq!(calls[1]["tool_choice"], "auto");
        let second = &calls[1];
        let msgs = second["messages"].as_array().unwrap();
        let assistant = msgs
            .iter()
            .find(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
            .expect("assistant tool-call turn appended");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "web_search");
        // The replayed call must be complete — the stub above 400s an
        // incomplete one, exactly as a real upstream does.
        assert_eq!(assistant["tool_calls"][0]["type"], "function");
        assert!(assistant["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("rust gateway"));
        let tool_msg = msgs
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("tool result appended");
        assert_eq!(tool_msg["tool_call_id"], "call_ws");
        assert!(tool_msg["content"]
            .as_str()
            .unwrap()
            .contains("About rust gateway"));
        // The converter streams the model's call as `server_tool_use`; the
        // trace contributes only its *result*, or the block is emitted twice.
        assert_eq!(
            text.matches("\"type\":\"server_tool_use\"").count(),
            1,
            "one server_tool_use block — not the streamed call plus a trace duplicate"
        );
        // The loop streams upstream now — every iteration is forwarded as it
        // arrives, which is what makes the rendition incremental.
        assert_eq!(second["stream"], true);
        assert_eq!(second["stream_options"]["include_usage"], true);
    }

    #[tokio::test]
    async fn search_path_rendition_is_incremental() {
        // The property divergence 1 recorded: the search path used to
        // synthesize the whole message and re-emit it, so each block arrived as
        // one whole-block delta and a client could paint blocks but never
        // tokens. The live loop forwards each upstream chunk, so a block's
        // delta index repeats — the same assertion the probe makes on the plain
        // path as its positive control.
        let seen: Arc<tokio::sync::Mutex<usize>> = Arc::new(tokio::sync::Mutex::new(0));
        let rx = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(move |body: Bytes| {
                    let rx = rx.clone();
                    async move {
                        let n = {
                            let mut n = rx.lock().await;
                            *n += 1;
                            *n
                        };
                        let _ = body;
                        let sse = if n == 1 {
                            // Turn 1: ask for a search.
                            format!(
                                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                                json!({"id":"c1","choices":[{"index":0,"finish_reason":null,
                                    "delta":{"tool_calls":[{"index":0,"id":"call_ws",
                                        "type":"function","function":{"name":"web_search",
                                            "arguments":"{\"query\":\"rust gateway\"}"}}]}}]}),
                                json!({"id":"c1","choices":[{"index":0,"delta":{},
                                    "finish_reason":"tool_calls"}],
                                    "usage":{"prompt_tokens":10,"completion_tokens":5}})
                            )
                        } else {
                            // Turn 2: the answer, in several chunks — the whole
                            // point is that each one reaches the client.
                            let mut s = String::new();
                            for piece in ["Found", " it", " here", "."] {
                                s += &format!(
                                    "data: {}\n\n",
                                    json!({"id":"c2","choices":[{"index":0,
                                        "finish_reason":null,"delta":{"content":piece}}]})
                                );
                            }
                            s += &format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({"id":"c2","choices":[{"index":0,"delta":{},
                                    "finish_reason":"stop"}],
                                    "usage":{"prompt_tokens":20,"completion_tokens":3}})
                            );
                            s
                        };
                        axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"

[search]
provider = "exa"
api_key = "test-key"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let mut gw = Gateway::new(Arc::new(cfg));
        gw.search = Some(Arc::new(crate::search::SearchManager::new(Some(Box::new(
            MockSearch,
        )))));
        let res = router(Arc::new(gw));

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":true,
                    "tools":[{"type":"web_search_20250305","name":"web_search"}],
                    "messages":[{"role":"user","content":[{"type":"text","text":"search for turnpike"}]}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();

        let indices: Vec<u64> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .filter(|v| v["type"] == "content_block_delta")
            .filter_map(|v| v["index"].as_u64())
            .collect();
        assert!(
            indices
                .iter()
                .any(|i| indices.iter().filter(|j| *j == i).count() > 1),
            "a block's deltas must repeat on the search path too: {indices:?}"
        );
        // Every delta of the answer reaches the client, in order.
        assert!(text.contains(r#""text":"Found""#));
        assert!(text.contains(r#""text":" it""#));
        assert!(text.contains(r#""text":" here""#));
        assert!(text.contains(r#""text":".""#));
    }

    #[test]
    fn a_failed_search_reports_an_anthropic_error_object() {
        // Anthropic: "On an error, `content` is a single error object rather
        // than a list of result blocks." turnpike used to emit a bare string
        // here, which a typed client cannot read as a search result.
        let blocks = search_trace_error_blocks(
            "srvtoolu_1",
            "rust",
            &crate::search::SearchError::Api("boom".into()),
        );
        let result = blocks
            .iter()
            .find(|b| b["type"] == "web_search_tool_result")
            .expect("result block");
        assert_eq!(result["content"]["type"], "web_search_tool_result_error");
        assert_eq!(result["content"]["error_code"], "unavailable");
        // The tool_use half still names the query the search attempted.
        let use_block = blocks
            .iter()
            .find(|b| b["type"] == "server_tool_use")
            .expect("use block");
        assert_eq!(use_block["input"]["query"], "rust");
    }

    #[test]
    fn search_budget_tightens_only_below_the_configured_budget() {
        let tool = |uses: Option<u64>| {
            let mut t = json!({"type": "web_search_20250305", "name": "web_search"});
            if let Some(u) = uses {
                t["max_uses"] = json!(u);
            }
            t
        };
        // Absent, zero and negative keep the configured budget.
        assert_eq!(request_search_budget(5, &json!({"tools": [tool(None)]})), 5);
        assert_eq!(
            request_search_budget(5, &json!({"tools": [tool(Some(0))]})),
            5
        );
        // A smaller cap tightens; a larger one cannot raise it.
        assert_eq!(
            request_search_budget(5, &json!({"tools": [tool(Some(2))]})),
            2
        );
        assert_eq!(
            request_search_budget(5, &json!({"tools": [tool(Some(9))]})),
            5
        );
        // Several search tools tighten to the smallest cap.
        assert_eq!(
            request_search_budget(5, &json!({"tools": [tool(Some(4)), tool(Some(1))]})),
            1
        );
        // A non-search tool's cap is none of the gateway's business.
        assert_eq!(
            request_search_budget(
                5,
                &json!({"tools": [{"type": "web_fetch_20250910", "max_uses": 1}]})
            ),
            5
        );
        assert_eq!(request_search_budget(5, &json!({})), 5);
    }

    #[test]
    fn relax_forced_tool_choice_rewrites_only_forced_choices() {
        fn relaxed(mut v: Value) -> Value {
            relax_forced_tool_choice(&mut v);
            v.get("tool_choice").cloned().unwrap_or(Value::Null)
        }
        // Anthropic's `any` arrives translated as "required", and a pin to
        // turnpike's own search alias as a function object: both are forced.
        assert_eq!(relaxed(json!({"tool_choice": "required"})), json!("auto"));
        assert_eq!(
            relaxed(json!({"tool_choice":
                {"type": "function", "function": {"name": "web_search"}}})),
            json!("auto")
        );
        // Unforced, or pinned to a tool that is the client's own: untouched.
        assert_eq!(relaxed(json!({"tool_choice": "auto"})), json!("auto"));
        assert_eq!(relaxed(json!({"tool_choice": "none"})), json!("none"));
        assert_eq!(
            relaxed(json!({"tool_choice":
                {"type": "function", "function": {"name": "get_weather"}}})),
            json!({"type": "function", "function": {"name": "get_weather"}})
        );
        // Absent stays absent: the key is not invented.
        let mut absent = json!({"model": "x"});
        assert!(!relax_forced_tool_choice(&mut absent));
        assert!(absent.get("tool_choice").is_none());
        // Reports whether it rewrote.
        assert!(relax_forced_tool_choice(
            &mut json!({"tool_choice": "required"})
        ));
    }

    /// A gateway routed at `addr` with the search middleware enabled.
    fn search_gateway(addr: std::net::SocketAddr) -> Router {
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4.1-flash"

[search]
provider = "exa"
api_key = "test-key"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let mut gw = Gateway::new(Arc::new(cfg));
        gw.search = Some(Arc::new(crate::search::SearchManager::new(Some(Box::new(
            MockSearch,
        )))));
        router(Arc::new(gw))
    }

    /// POST a `/v1/messages` body, returning (status, body text).
    async fn send_messages(app: Router, body: &str) -> (StatusCode, String) {
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = tower::ServiceExt::oneshot(app, req).await.unwrap();
        let status = res.status();
        let bytes = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// A stub upstream that rejects a *forced* `tool_choice` exactly as a
    /// reasoning-mode provider does — the reported 400 — and otherwise runs
    /// the two-call search loop (tool call, then final answer). Returns the
    /// bound address and the request bodies it saw.
    async fn forced_choice_rejecting_upstream(
    ) -> (std::net::SocketAddr, Arc<tokio::sync::Mutex<Vec<Value>>>) {
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rx = seen.clone();
        let stub = axum::Router::new().route(
            "/v1/chat/completions",
            post(move |body: Bytes| {
                let rx = rx.clone();
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let forced = match v.get("tool_choice") {
                        Some(Value::String(s)) => s != "auto" && s != "none",
                        Some(_) => true,
                        None => false,
                    };
                    let n = {
                        let mut g = rx.lock().await;
                        g.push(v);
                        g.len()
                    };
                    if forced {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error": {
                                "type": "invalid_request_error",
                                "message": "Thinking mode does not support this tool_choice"
                            }})),
                        );
                    }
                    if n == 1 {
                        return (
                            StatusCode::OK,
                            Json(json!({
                                "id": "c1", "object": "chat.completion", "model": "deepseek-v4.1-flash",
                                "choices": [{"index": 0, "finish_reason": "tool_calls",
                                    "message": {"role": "assistant", "content": null,
                                        "tool_calls": [{"id": "call_ws", "type": "function",
                                            "function": {"name": "web_search",
                                                "arguments": "{\"query\":\"turnpike\"}"}}]}}],
                                "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": "c2", "object": "chat.completion", "model": "deepseek-v4.1-flash",
                            "choices": [{"index": 0, "finish_reason": "stop",
                                "message": {"role": "assistant", "content": "Answered."}}],
                            "usage": {"prompt_tokens": 20, "completion_tokens": 3}
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, stub.into_make_service())
                .await
                .unwrap()
        });
        (addr, seen)
    }

    /// The reported failure, end to end. Iteration 0 used to forward the
    /// client's forced choice, the upstream 400'd it, and `bridge()` handed
    /// that 400 straight to the client with no search having run.
    #[tokio::test]
    async fn search_middleware_relaxes_a_pinned_web_search_choice() {
        let (addr, seen) = forced_choice_rejecting_upstream().await;
        let (status, text) = send_messages(
            search_gateway(addr),
            r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                "tools":[{"type":"web_search_20250305","name":"web_search"}],
                "tool_choice":{"type":"tool","name":"web_search"},
                "messages":[{"role":"user","content":[{"type":"text","text":"test web_search"}]}]}"#,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "client got the upstream 400: {text}"
        );
        // The search actually executed, and its trace is in the answer.
        assert!(text.contains("\"type\":\"server_tool_use\""));
        assert!(text.contains("\"type\":\"web_search_tool_result\""));
        assert!(text.contains("Answered."));
        let calls = seen.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["tool_choice"], "auto");
        assert_eq!(calls[1]["tool_choice"], "auto");
    }

    /// `{"type":"any"}` translates to `"required"` — forced, and rejected by a
    /// reasoning-mode upstream just the same.
    #[tokio::test]
    async fn search_middleware_relaxes_an_anthropic_any_choice() {
        let (addr, seen) = forced_choice_rejecting_upstream().await;
        let (status, text) = send_messages(
            search_gateway(addr),
            r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                "tools":[{"type":"web_search_20250305","name":"web_search"}],
                "tool_choice":{"type":"any"},
                "messages":[{"role":"user","content":[{"type":"text","text":"test web_search"}]}]}"#,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "client got the upstream 400: {text}"
        );
        assert!(text.contains("\"type\":\"server_tool_use\""));
        let calls = seen.lock().await;
        assert_eq!(calls[0]["tool_choice"], "auto");
    }

    /// A pin to the client's *own* tool is the client's contract, not the
    /// middleware's: it forwards verbatim, and the tool call passes back — the
    /// middleware does not execute it and does not search.
    #[tokio::test]
    async fn search_middleware_leaves_a_pin_on_a_client_tool_alone() {
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rx = seen.clone();
        let stub = axum::Router::new().route(
            "/v1/chat/completions",
            post(move |body: Bytes| {
                let rx = rx.clone();
                async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    rx.lock().await.push(v);
                    (
                        StatusCode::OK,
                        Json(json!({
                            "id": "c1", "object": "chat.completion", "model": "deepseek-v4.1-flash",
                            "choices": [{"index": 0, "finish_reason": "tool_calls",
                                "message": {"role": "assistant", "content": null,
                                    "tool_calls": [{"id": "call_w", "type": "function",
                                        "function": {"name": "get_weather",
                                            "arguments": "{\"city\":\"Paris\"}"}}]}}],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                        })),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, stub.into_make_service())
                .await
                .unwrap()
        });

        let (status, text) = send_messages(
            search_gateway(addr),
            r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                "tools":[{"type":"web_search_20250305","name":"web_search"},
                         {"name":"get_weather","description":"weather",
                          "input_schema":{"type":"object","properties":{"city":{"type":"string"}}}}],
                "tool_choice":{"type":"tool","name":"get_weather"},
                "messages":[{"role":"user","content":[{"type":"text","text":"weather in Paris?"}]}]}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The client's own tool call comes back; no search ran.
        assert!(text.contains("\"name\":\"get_weather\""));
        assert!(!text.contains("server_tool_use"));
        let calls = seen.lock().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["tool_choice"],
            json!({"type": "function", "function": {"name": "get_weather"}})
        );
    }

    #[tokio::test]
    async fn search_middleware_disabled_strips_server_tools() {
        // No [search] config → server tools are dropped, not forwarded.
        let seen: Arc<tokio::sync::Mutex<Option<Value>>> = Arc::new(tokio::sync::Mutex::new(None));
        let rx = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|body: Bytes| async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    *rx.lock().await = Some(v);
                    Json(json!({
                        "id": "c1", "object": "chat.completion", "model": "m",
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "hi"}}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "m"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let gw = Arc::new(Gateway::new(Arc::new(cfg)));
        let res = router(gw);

        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .body(Body::from(
                r#"{"model":"claude-sonnet-5","max_tokens":8,
                    "tools":[{"type":"web_search_20250305","name":"web_search"}],
                    "messages":[{"role":"user","content":"x"}]}"#,
            ))
            .unwrap();
        let res = tower::ServiceExt::oneshot(res, req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let openai = seen.lock().await.take().unwrap();
        assert!(openai.get("tools").is_none(), "server tools stripped");
    }

    // -----------------------------------------------------------------------
    // Per-route targets: load-balance and failover
    // -----------------------------------------------------------------------

    /// A stub `POST /v1/messages` upstream that always answers `status`, and
    /// counts how many requests it received.
    ///
    /// The counter is the assertion that matters for the exclusions: "exactly
    /// one upstream request" is what distinguishes a committed failure from a
    /// retry, and it cannot be read off the client's response alone.
    async fn stub_upstream(
        status: StatusCode,
        body: Value,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/messages",
                post(move |_body: Bytes| {
                    let counter = counter.clone();
                    let body = body.clone();
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (status, Json(body))
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        (format!("http://{addr}"), hits)
    }

    /// A healthy Anthropic-shaped reply, tagged so the caller can tell which
    /// target served the request.
    fn ok_reply(tag: &str) -> Value {
        json!({"id":"msg_1","type":"message","role":"assistant",
               "content":[{"type":"text","text":tag}],
               "model":"claude-sonnet-4-5","stop_reason":"end_turn",
               "usage":{"input_tokens":1,"output_tokens":1}})
    }

    /// Send one Anthropic request through the router and hand back the reply.
    async fn send(gw: Arc<Gateway>, model: &str) -> Response {
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .body(Body::from(format!(
                r#"{{"model":"{model}","max_tokens":16,"messages":[{{"role":"user","content":[{{"type":"text","text":"hi"}}]}}]}}"#
            )))
            .unwrap();
        tower::ServiceExt::oneshot(router(gw), req).await.unwrap()
    }

    /// The text of the first content block, for identifying which target
    /// answered.
    async fn reply_text(res: Response) -> String {
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        v["content"][0]["text"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn is_retryable_is_429_and_5xx_only() {
        // The per-target class: this provider is busy or this host is down.
        assert!(is_retryable(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_retryable(StatusCode::BAD_GATEWAY));
        assert!(is_retryable(StatusCode::SERVICE_UNAVAILABLE));
        assert!(is_retryable(StatusCode::GATEWAY_TIMEOUT));
        // The per-request class: every target fails identically, so retrying
        // multiplies latency to return the same error.
        assert!(!is_retryable(StatusCode::BAD_REQUEST));
        assert!(!is_retryable(StatusCode::UNPROCESSABLE_ENTITY));
        assert!(!is_retryable(StatusCode::UNAUTHORIZED));
        assert!(!is_retryable(StatusCode::FORBIDDEN));
        assert!(!is_retryable(StatusCode::NOT_FOUND));
        assert!(!is_retryable(StatusCode::REQUEST_TIMEOUT));
        // A success is never a retry, however it is spelled.
        assert!(!is_retryable(StatusCode::OK));
    }

    #[tokio::test]
    async fn round_robin_cycles_in_order() {
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "load-balance"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));

        // Four requests → a, b, a, b. Order is the assertion: a cursor that is
        // rebuilt per request would give a, a, a, a.
        let seen: Vec<String> = {
            let mut out = Vec::new();
            for _ in 0..4 {
                out.push(reply_text(send(gw.clone(), "claude-sonnet-5").await).await);
            }
            out
        };
        assert_eq!(seen, vec!["from-a", "from-b", "from-a", "from-b"]);
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn round_robin_counter_is_per_route() {
        // Two load-balance routes over the same two stubs. If the cursor were
        // keyed by target index rather than route id, the two routes would
        // share one cursor and this would desynchronize.
        let (a, _) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, _) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."r-one"]
provider = "a"
model = "m-a"
strategy = "load-balance"

[[routes."r-one".target]]
provider = "b"
model = "m-b"

[routes."r-two"]
provider = "a"
model = "m-a"
strategy = "load-balance"

[[routes."r-two".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));

        // Interleave the two routes. Each has its own cursor, so each sees its
        // own a,b,a,b.
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(reply_text(send(gw.clone(), "r-one").await).await);
            seen.push(reply_text(send(gw.clone(), "r-two").await).await);
        }
        assert_eq!(
            seen,
            vec!["from-a", "from-a", "from-b", "from-b", "from-a", "from-a"]
        );
    }

    #[tokio::test]
    async fn static_route_ignores_round_robin() {
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
# no strategy: the default, and today's behavior exactly

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));

        // Declaring targets under `static` is inert: the route is still target
        // 0 on every request. This is the compatibility guarantee.
        for _ in 0..3 {
            assert_eq!(
                reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
                "from-a"
            );
        }
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // -- cache affinity (the `cache_affinity` knob) --------------------------

    /// A two-target `load-balance` route that opted into cache affinity.
    ///
    /// `b` is declared as the second target, so target 0 is `a`: a new
    /// conversation pins to `a`, where plain round-robin would have alternated
    /// a, b, a.
    fn affinity_gw(a: &str, b: &str) -> Arc<Gateway> {
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "load-balance"
cache_affinity = true

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )))
    }

    /// Like `send`, parameterized by the raw body: affinity tests need control
    /// of the head (system, first message) to make and break conversation
    /// keys, which the fixed replay `send` cannot.
    async fn send_body(gw: Arc<Gateway>, body: &str) -> Response {
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .body(Body::from(body.to_string()))
            .unwrap();
        tower::ServiceExt::oneshot(router(gw), req).await.unwrap()
    }

    #[tokio::test]
    async fn cache_affinity_sticks_one_conversation_to_one_target() {
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = affinity_gw(&a, &b);

        // The same body replayed is one conversation: turn 1 is a miss that
        // takes the next round-robin slot, turns 2 and 3 hit the pin.
        for _ in 0..3 {
            assert_eq!(
                reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
                "from-a"
            );
        }
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cache_affinity_spreads_distinct_conversations() {
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = affinity_gw(&a, &b);
        let conv = |system: &str| {
            format!(
                r#"{{"model":"claude-sonnet-5","max_tokens":16,"system":"{system}",
                    "messages":[{{"role":"user","content":[{{"type":"text","text":"hi"}}]}}]}}"#
            )
        };

        // The first send of each conversation is a miss and consumes the next
        // round-robin slot, so they land on different targets; after that each
        // sticks to its own.
        let first = reply_text(send_body(gw.clone(), &conv("one")).await).await;
        let second = reply_text(send_body(gw.clone(), &conv("two")).await).await;
        let third = reply_text(send_body(gw.clone(), &conv("one")).await).await;
        let fourth = reply_text(send_body(gw.clone(), &conv("two")).await).await;
        assert_eq!(first, "from-a");
        assert_eq!(second, "from-b");
        assert_eq!(third, "from-a");
        assert_eq!(fourth, "from-b");
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn an_expired_pin_is_treated_as_a_miss() {
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = affinity_gw(&a, &b);
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-a"
        );

        // Age every pin past the TTL — about the provider's cache lifetime.
        // The pin that outlives a warm cache holds no cache to hit, so it is
        // worthless rather than sticky.
        {
            let mut pins = gw.affinity.lock().unwrap();
            for route in pins.values_mut() {
                for pin in route.values_mut() {
                    pin.last_seen -= AFFINITY_TTL + std::time::Duration::from_secs(10);
                }
            }
        }

        // The expired key is a miss: it consumes the next round-robin slot
        // (b), then the fresh pin re-sticks.
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_fallback_serve_moves_the_pin_to_the_target_that_answered() {
        let (a, a_hits) =
            stub_upstream(StatusCode::INTERNAL_SERVER_ERROR, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = affinity_gw(&a, &b);

        // First turn: the pinned target 500s (retryable), the fallback serves,
        // and the pin moves — the fallback now holds the conversation's
        // prompt, so the cache moved with it.
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        // Second turn: straight to `b`, without re-paying the 500.
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_relayed_4xx_does_not_move_the_pin() {
        // `400` is fatal: committed, not fallen over from. And nothing was
        // served, so the pin does not move — the next turn retries the pinned
        // target first, exactly as the down-then-back case wants.
        let (a, a_hits) = stub_upstream(StatusCode::BAD_REQUEST, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = affinity_gw(&a, &b);

        for _ in 0..2 {
            let res = send(gw.clone(), "claude-sonnet-5").await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // -----------------------------------------------------------------------
    // Bridged-path failover
    //
    // A bridged target fails over at its own first-contact boundary. The stubs
    // here are OpenAI-spec (`/v1/chat/completions`); the earlier failover tests
    // all use Anthropic-spec stubs, which is exactly how a committed bridged
    // 5xx survived unnoticed in the suite while `classify` saw only the
    // passthrough route.
    // -----------------------------------------------------------------------

    /// A `/v1/chat/completions` stub upstream, the bridge-direction twin of
    /// `stub_upstream`: tagged reply on 2xx, tagged error body otherwise.
    async fn openai_stub(
        status: StatusCode,
        tag: &str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let tag = tag.to_string();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(move |_body: Bytes| {
                    let counter = counter.clone();
                    let tag = tag.clone();
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = if status.is_success() {
                            json!({"id": "c1", "object": "chat.completion", "model": "m-x",
                                "choices": [{"index": 0, "finish_reason": "stop",
                                    "message": {"role": "assistant", "content": tag}}],
                                "usage": {"prompt_tokens": 10, "completion_tokens": 1}})
                        } else {
                            json!({"error": {"message": tag, "type": "api_error"}})
                        };
                        (status, Json(body))
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        (format!("http://{addr}"), hits)
    }

    /// A two-target gateway over OpenAI-spec providers — every target in the
    /// chain goes through `bridge`, which is what the real routed configs
    /// look like.
    async fn bridged_gw(
        strategy: &str,
        affinity: bool,
    ) -> (
        Arc<Gateway>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (a, a_hits) = openai_stub(StatusCode::INTERNAL_SERVER_ERROR, "from-a").await;
        let (b, b_hits) = openai_stub(StatusCode::OK, "from-b").await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "openai"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "openai"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "{strategy}"
cache_affinity = {affinity}

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        (gw, a_hits, b_hits)
    }

    #[tokio::test]
    async fn a_bridged_targets_5xx_fails_over() {
        // The gap this pins: on the bridged path the non-2xx upstream was
        // converted inside `bridge` and committed as `Attempt::Responded` —
        // `classify` only ever saw the raw response on the passthrough route,
        // so a bridged chain's 500 silently could not fall over. Now `bridge`
        // sorts its own `Attempt`, and the retryable status moves the chain.
        let (gw, a_hits, b_hits) = bridged_gw("failover", false).await;
        let res = send(gw.clone(), "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::OK, "a bridged 5xx must fail over");
        assert_eq!(reply_text(res).await, "from-b");
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_relayed_bridged_4xx_commits() {
        // The exclusion, on the bridged route: 400 is per-request — the same
        // error on every target — so it commits and the secondary is never
        // contacted. The bridged twin of `failover_stops_on_400`.
        let (gw, a_hits, b_hits) = {
            // Rebuild with a 400-answering primary, rebinding so the tagged
            // stub's fixed status matches.
            let (a, a_hits) = openai_stub(StatusCode::BAD_REQUEST, "from-a").await;
            let (b, b_hits) = openai_stub(StatusCode::OK, "from-b").await;
            let cfg_text = format!(
                r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "openai"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "openai"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
            );
            let gw = Arc::new(Gateway::new(Arc::new(
                toml::from_str::<Config>(&cfg_text).unwrap(),
            )));
            (gw, a_hits, b_hits)
        };
        let res = send(gw.clone(), "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_bridged_fallback_serve_re_points_the_pin() {
        // The re-point contract on bridged targets — the shape the real config
        // is in: turn 1's pinned target 500s, the fallback serves, the pin
        // moves with the cache; turn 2 goes straight to `b` without re-paying
        // the 500.
        let (gw, a_hits, b_hits) = bridged_gw("load-balance", true).await;
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(
            reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_search_loop_failure_past_iteration_zero_stays_fatal() {
        // The boundary `bridge()` alone owns. Iteration 0 is first contact: a
        // retryable status there fails over like anything else. From iteration
        // 1 the searches are already spent on this target — a retry would
        // re-run them on the next one for a turn that already paid for them —
        // so the failure is fatal and the fallback is never contacted. One
        // stub plays both halves: call 1 answers the tool call, call 2 fails
        // retryably, and `b` must see zero.
        let a_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = a_hits.clone();
        let a_stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(move |_body: Bytes| {
                    let counter = counter.clone();
                    async move {
                        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        if n == 1 {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "id": "c1", "object": "chat.completion", "model": "m",
                                    "choices": [{"index": 0, "finish_reason": "tool_calls",
                                        "message": {"role": "assistant", "content": null,
                                            "tool_calls": [{"id": "call_ws", "type": "function",
                                                "function": {"name": "web_search",
                                                    "arguments": "{\"query\":\"x\"}"}}]}}],
                                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                                })),
                            )
                        } else {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({"error": {"message": "down", "type": "api_error"}})),
                            )
                        }
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, a_stub).await.unwrap() });
        let (b, b_hits) = openai_stub(StatusCode::OK, "from-b").await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "openai"
base_url = "http://{a_addr}"
api_key = "k"

[providers.b]
spec = "openai"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"

[search]
provider = "exa"
api_key = "test-key"
"#
        );
        let mut gw = Gateway::new(Arc::new(toml::from_str::<Config>(&cfg_text).unwrap()));
        gw.search = Some(Arc::new(crate::search::SearchManager::new(Some(Box::new(
            MockSearch,
        )))));
        let gw = Arc::new(gw);

        let (status, _text) = send_messages(
            router(gw.clone()),
            r#"{"model":"claude-sonnet-5","max_tokens":64,"stream":false,
                "tools":[{"type":"web_search_20250305","name":"web_search"}],
                "messages":[{"role":"user","content":[{"type":"text","text":"search it"}]}]}"#,
        )
        .await;
        // Iteration 1's 500 surfaces as-is: fatal, not walked down the chain.
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            a_hits.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both of the loop's iterations went to the primary"
        );
        assert_eq!(
            b_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a mid-loop failure must not reach the fallback"
        );
    }

    /// A failover route: primary `a`, secondary `b`. Returns the gateway and
    /// both hit counters.
    async fn failover_gateway(
        primary_status: StatusCode,
        primary_body: Value,
        secondary_status: StatusCode,
    ) -> (
        Arc<Gateway>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let (a, a_hits) = stub_upstream(primary_status, primary_body).await;
        let (b, b_hits) = stub_upstream(secondary_status, ok_reply("from-b")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        (gw, a_hits, b_hits)
    }

    #[tokio::test]
    async fn failover_moves_on_429() {
        let (gw, a_hits, b_hits) = failover_gateway(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}),
            StatusCode::OK,
        )
        .await;
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(reply_text(res).await, "from-b");
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failover_moves_on_5xx() {
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let (gw, a_hits, b_hits) = failover_gateway(
                status,
                json!({"type":"error","error":{"type":"api_error","message":"upstream broke"}}),
                StatusCode::OK,
            )
            .await;
            let res = send(gw, "claude-sonnet-5").await;
            assert_eq!(res.status(), StatusCode::OK, "{status} should fail over");
            assert_eq!(reply_text(res).await, "from-b");
            assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn failover_moves_on_transport_error() {
        // A primary whose port nothing is listening on: the connection is
        // refused, which is the third retryable trigger.
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.dead]
spec = "anthropic"
base_url = "http://127.0.0.1:1"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "dead"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(reply_text(res).await, "from-b");
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failover_stops_on_400() {
        // The exclusion, asserted as a request count: a malformed request
        // would fail identically everywhere, so retrying only multiplies
        // latency. Exactly one upstream hit.
        let (gw, a_hits, b_hits) = failover_gateway(
            StatusCode::BAD_REQUEST,
            json!({"type":"error","error":{"type":"invalid_request_error","message":"bad param"}}),
            StatusCode::OK,
        )
        .await;
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            b_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a per-request failure must not reach the secondary"
        );
    }

    #[tokio::test]
    async fn failover_stops_on_401() {
        // 401 is deliberately outside v1's retryable set. A rotated key is a
        // target-level problem, but retrying it silently is how a dead primary
        // goes unnoticed — so it commits, and `doctor`'s `key-resolvable`
        // check is what surfaces it.
        let (gw, a_hits, b_hits) = failover_gateway(
            StatusCode::UNAUTHORIZED,
            json!({"type":"error","error":{"type":"authentication_error","message":"revoked"}}),
            StatusCode::OK,
        )
        .await;
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failover_exhausted_returns_first_targets_error() {
        // Both targets refuse. The client gets the *primary's* body — the one
        // the user configured, and the likeliest to explain the real problem.
        let (gw, a_hits, b_hits) = failover_gateway(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"type":"error","error":{"type":"rate_limit_error","message":"primary is busy"}}),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["message"], "primary is busy");
        // Budget is the target count: each target got exactly one try.
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failover_chain_stops_at_first_success() {
        // A three-target chain where the secondary answers: the tertiary must
        // never be contacted. (The budget is the target count, not a retry
        // count — a flaky primary cannot walk the whole chain.)
        let (a, a_hits) = stub_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"type":"error","error":{"type":"rate_limit_error","message":"busy"}}),
        )
        .await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let (c, c_hits) = stub_upstream(StatusCode::OK, ok_reply("from-c")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[providers.c]
spec = "anthropic"
base_url = "{c}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"

[[routes."claude-sonnet-5".target]]
provider = "c"
model = "m-c"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(reply_text(res).await, "from-b");
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            c_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the chain stops at the first target that answers"
        );
    }

    #[tokio::test]
    async fn failover_across_provider_specs_uses_the_right_path() {
        // Primary is Anthropic-spec and broken; secondary is OpenAI-spec, so
        // the retry has to take the *bridge* branch. The translation path is
        // chosen per attempt, which is what makes cross-spec failover work.
        let (a, a_hits) = stub_upstream(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"type":"error","error":{"type":"api_error","message":"down"}}),
        )
        .await;
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    Json(json!({
                        "id": "chatcmpl-1", "object": "chat.completion", "model": "m-b",
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "from-openai"}}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1}
                    }))
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "openai"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        let res = send(gw, "claude-sonnet-5").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(reply_text(res).await, "from-openai");
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn load_balance_single_target_is_target_zero() {
        // `doctor` warns about a 1-target load-balance route because it is
        // indistinguishable from `static`; the runtime agrees and is a no-op
        // rather than a panic on `% 1`.
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "a"
model = "m-a"
strategy = "load-balance"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        for _ in 0..3 {
            assert_eq!(
                reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
                "from-a"
            );
        }
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    // -- peak-hours selection -----------------------------------------------

    /// The target list of a `peak-hours` route, parsed from text so these tests
    /// drive real `PeakWindow`s rather than hand-built ones. Each entry in
    /// `windows` is one target's window list; an empty list means "always
    /// available".
    fn peak_route(windows: &[&[&str]]) -> crate::config::RouteResolution {
        let mut providers = String::new();
        let mut targets = String::new();
        for (i, w) in windows.iter().enumerate() {
            providers.push_str(&format!(
                "\n[providers.p{i}]\nspec = \"anthropic\"\nbase_url = \"http://127.0.0.1:1\"\n"
            ));
            targets.push_str(&format!(
                "\n[[routes.\"r\".target]]\nprovider = \"p{i}\"\nmodel = \"m{i}\"\n"
            ));
            if !w.is_empty() {
                let list = w
                    .iter()
                    .map(|s| format!("{s:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                targets.push_str(&format!("peak_hours = [{list}]\n"));
            }
        }
        let cfg_text = format!(
            "[server]\nlisten = \"127.0.0.1:8710\"\n{providers}\n\
             [routes.\"r\"]\nstrategy = \"peak-hours\"\n{targets}"
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        cfg.resolve_route("r").unwrap()
    }

    /// Like [`peak_route`], but each target also carries a `peak_days` list.
    /// A `(window, days)` pair: an empty window writes no `peak_hours`, an
    /// empty days list writes no `peak_days` (i.e. all seven).
    fn peak_route_days(targets: &[(&str, &[&str])]) -> crate::config::RouteResolution {
        let mut providers = String::new();
        let mut blocks = String::new();
        for (i, (window, days)) in targets.iter().enumerate() {
            providers.push_str(&format!(
                "\n[providers.p{i}]\nspec = \"anthropic\"\nbase_url = \"http://127.0.0.1:1\"\n"
            ));
            blocks.push_str(&format!(
                "\n[[routes.\"r\".target]]\nprovider = \"p{i}\"\nmodel = \"m{i}\"\n"
            ));
            if !window.is_empty() {
                blocks.push_str(&format!("peak_hours = [{window:?}]\n"));
            }
            if !days.is_empty() {
                let list = days
                    .iter()
                    .map(|d| format!("{d:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                blocks.push_str(&format!("peak_days = [{list}]\n"));
            }
        }
        let cfg_text = format!(
            "[server]\nlisten = \"127.0.0.1:8710\"\n{providers}\n\
             [routes.\"r\"]\nstrategy = \"peak-hours\"\n{blocks}"
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        cfg.resolve_route("r").unwrap()
    }

    #[test]
    fn peak_pick_skips_a_target_inside_its_own_window() {
        let res = peak_route(&[&["10:00-11:00"], &[]]);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(10 * 60 + 30)), 1);
        // Half-open: 11:00 is the first minute *outside* [10:00, 11:00).
        assert_eq!(peak_pick(&res.targets, PeakClock::at(11 * 60)), 0);
    }

    #[test]
    fn peak_pick_prefers_the_first_available_target() {
        // Both free: the earlier one wins.
        assert_eq!(
            peak_pick(&peak_route(&[&[], &[]]).targets, PeakClock::at(0)),
            0
        );
        // The first two are in peak, so the third serves.
        let res = peak_route(&[&["00:00-23:59"], &["00:00-23:59"], &[]]);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(5 * 60)), 2);
    }

    #[test]
    fn peak_pick_falls_back_to_target_zero_when_everything_is_in_peak() {
        // Price never refuses a request: with no free target, the chain's first
        // serves.
        let res = peak_route(&[&["00:00-23:59"], &["00:00-23:59"]]);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(12 * 60)), 0);
    }

    #[test]
    fn peak_pick_reads_a_wrapping_window() {
        // 22:00-02:00 UTC covers 23:00 and 01:00, but not noon.
        let res = peak_route(&[&["22:00-02:00"], &[]]);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(23 * 60)), 1);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(60)), 1);
        assert_eq!(peak_pick(&res.targets, PeakClock::at(12 * 60)), 0);
    }

    #[test]
    fn peak_pick_honors_a_weekday_filter() {
        // Target 0 is pricey 10:00-11:00, but only Mondays. On any other day
        // its window is off, so it reads as free and keeps the head.
        let res = peak_route_days(&[("10:00-11:00", &["mon"]), ("", &[])]);
        let monday = PeakClock {
            weekday: crate::config::Weekday::Mon,
            minute: 10 * 60 + 30,
        };
        let tuesday = PeakClock {
            weekday: crate::config::Weekday::Tue,
            minute: 10 * 60 + 30,
        };
        assert_eq!(peak_pick(&res.targets, monday), 1, "Monday: in peak");
        assert_eq!(peak_pick(&res.targets, tuesday), 0, "Tuesday: window off");
    }

    /// `HH:MM-HH:MM` for a window that contains `minute` with several minutes of
    /// slack on each side, so the assertion cannot be broken by a clock tick
    /// between building the config and handling the request.
    fn window_containing(minute: u32) -> String {
        let start = (minute + 1440 - 3) % 1440;
        let end = (minute + 4) % 1440;
        format!(
            "{:02}:{:02}-{:02}:{:02}",
            start / 60,
            start % 60,
            end / 60,
            end % 60
        )
    }

    /// A ten-minute window far enough from `minute` that it can never contain
    /// it, whatever the wrap.
    fn window_clear_of(minute: u32) -> String {
        let start = (minute + 600) % 1440;
        let end = (minute + 610) % 1440;
        format!(
            "{:02}:{:02}-{:02}:{:02}",
            start / 60,
            start % 60,
            end / 60,
            end % 60
        )
    }

    /// A two-target `peak-hours` route. `a` carries `a_windows`, `b` carries
    /// `b_windows`; an empty string writes no `peak_hours` key.
    fn peak_gateway(a: &str, b: &str, a_windows: &str, b_windows: &str) -> Arc<Gateway> {
        let attr = |w: &str| {
            if w.is_empty() {
                String::new()
            } else {
                format!("peak_hours = [\"{w}\"]\n")
            }
        };
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
strategy = "peak-hours"

[[routes."claude-sonnet-5".target]]
provider = "a"
model = "m-a"
{}

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
{}
"#,
            attr(a_windows),
            attr(b_windows)
        );
        Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )))
    }

    #[tokio::test]
    async fn peak_hours_serves_the_alternate_inside_the_window() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        // The primary is pricey right now; the free alternate serves.
        let gw = peak_gateway(&a, &b, &window_containing(now), "");
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(
            a_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the in-peak primary must not serve"
        );
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn peak_hours_serves_the_primary_outside_the_window() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        // The primary's window is nowhere near now, so it serves even though
        // the alternate is declared free.
        let gw = peak_gateway(&a, &b, &window_clear_of(now), "");
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-a"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn peak_hours_all_in_peak_serves_target_zero() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = peak_gateway(&a, &b, &window_containing(now), &window_containing(now));
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-a"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_failing_peak_pick_falls_back_to_the_rest_of_the_chain() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) =
            stub_upstream(StatusCode::INTERNAL_SERVER_ERROR, ok_reply("from-b")).await;
        // `b` is picked (the primary is in peak) and 500s; the chain's remaining
        // target — the in-peak primary — serves. Availability beats cost.
        let gw = peak_gateway(&a, &b, &window_containing(now), "");
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-a"
        );
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // -- peak awareness as a modifier for any strategy ------------------------

    /// A two-target route with a chosen strategy and the peak-awareness flag.
    /// `a` carries `a_windows`; `b` is always free.
    fn peak_aware_gateway(
        strategy: &str,
        respect: bool,
        a: &str,
        b: &str,
        a_windows: &str,
    ) -> Arc<Gateway> {
        let attr = if a_windows.is_empty() {
            String::new()
        } else {
            format!("peak_hours = [\"{a_windows}\"]\n")
        };
        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "{a}"
api_key = "k"

[providers.b]
spec = "anthropic"
base_url = "{b}"
api_key = "k"

[routes."claude-sonnet-5"]
strategy = "{strategy}"
respect_peak_hours = {respect}

[[routes."claude-sonnet-5".target]]
provider = "a"
model = "m-a"
{attr}

[[routes."claude-sonnet-5".target]]
provider = "b"
model = "m-b"
"#
        );
        Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )))
    }

    #[tokio::test]
    async fn peak_awareness_works_on_a_static_route() {
        // The modifier is what makes the windows apply here: `static` alone
        // would serve the configured primary.
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = peak_aware_gateway("static", true, &a, &b, &window_containing(now));
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn peak_windows_are_ignored_without_the_flag() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = peak_aware_gateway("static", false, &a, &b, &window_containing(now));
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-a"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn load_balance_with_peak_awareness_rotates_only_free_targets() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        let gw = peak_aware_gateway("load-balance", true, &a, &b, &window_containing(now));
        for _ in 0..3 {
            assert_eq!(
                reply_text(send(gw.clone(), "claude-sonnet-5").await).await,
                "from-b"
            );
        }
        assert_eq!(
            a_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an in-peak target must not take a rotation slot while one is free"
        );
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn failover_with_peak_awareness_tries_the_free_target_first() {
        let now = utc_peak_clock().minute;
        let (a, a_hits) = stub_upstream(StatusCode::OK, ok_reply("from-a")).await;
        let (b, b_hits) = stub_upstream(StatusCode::OK, ok_reply("from-b")).await;
        // Both healthy, so ordering decides: without the flag, failover would
        // serve the configured primary `a` first.
        let gw = peak_aware_gateway("failover", true, &a, &b, &window_containing(now));
        assert_eq!(
            reply_text(send(gw, "claude-sonnet-5").await).await,
            "from-b"
        );
        assert_eq!(a_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(b_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_affinity_pin_outside_the_pool_is_re_rolled() {
        // A pin only answers while its target is in the eligible pool: under
        // peak awareness a pinned pair can enter a pricey window, and steering
        // the conversation back to it would defeat the schedule.
        let gw = peak_aware_gateway(
            "load-balance",
            true,
            "http://127.0.0.1:1",
            "http://127.0.0.1:2",
            "",
        );
        let res = gw.config.resolve_route("claude-sonnet-5").unwrap();
        let key = [7u8; 32];
        assert_eq!(gw.select_affinity(&res, key, &[0, 1]), 0);
        assert_eq!(
            gw.select_affinity(&res, key, &[0, 1]),
            0,
            "a hit keeps the pin"
        );
        // The pinned target is now in peak: the pool no longer contains it.
        assert_eq!(gw.select_affinity(&res, key, &[1]), 1);
        assert_eq!(gw.select_affinity(&res, key, &[1]), 1, "the new pin sticks");
    }

    // -- disabled targets -----------------------------------------------------

    /// A config whose only target is disabled: the route exists but nothing may
    /// serve it.
    fn no_enabled_target_gateway() -> Arc<Gateway> {
        let cfg_text = r#"
[server]
listen = "127.0.0.1:8710"

[providers.a]
spec = "anthropic"
base_url = "http://127.0.0.1:1"
api_key = "k"

[routes."r"]
[[routes."r".target]]
provider = "a"
model = "m"
enabled = false
"#;
        Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(cfg_text).unwrap(),
        )))
    }

    #[tokio::test]
    async fn a_route_with_no_enabled_target_is_a_503() {
        // A 404 ("unknown model") would misdescribe a route that exists; the
        // gateway names the real reason instead.
        let res = send(no_enabled_target_gateway(), "r").await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["type"], "error");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no enabled target"),
            "{v}"
        );
    }

    #[tokio::test]
    async fn the_catalog_omits_a_route_without_an_enabled_target() {
        let gw = no_enabled_target_gateway();
        let req = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header("host", "127.0.0.1:8710")
            .body(Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(router(gw), req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert!(
            v["data"].as_array().unwrap().is_empty(),
            "an unservable route must not be advertised: {v}"
        );
    }

    #[test]
    fn is_retryable_ignores_redirect_statuses() {
        // 3xx is not a target-level failure and not a success; it lands in the
        // non-retryable bucket, so it is relayed rather than retried.
        assert!(!is_retryable(StatusCode::MOVED_PERMANENTLY));
        assert!(!is_retryable(StatusCode::FOUND));
    }

    // -- affinity fingerprint -------------------------------------------------

    #[test]
    fn appending_turns_keeps_the_affinity_key() {
        let mut req = json!({
            "model": "m",
            "system": "s",
            "messages": [{"role": "user", "content": "first"}],
        });
        let key = affinity_key(&req).unwrap();
        req["messages"] = json!([
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "second"},
        ]);
        // Growth along the tail is the one property the head hash exists for:
        // a key that moved per turn would re-roll every stick, and one
        // re-roll costs a full-price re-read of the entire prompt.
        assert_eq!(affinity_key(&req), Some(key));
    }

    #[test]
    fn the_key_tracks_every_term_of_the_head() {
        let req = json!({
            "model": "m",
            "system": "s",
            "messages": [{"role": "user", "content": "first"}],
        });
        let key = affinity_key(&req).unwrap();
        for tweak in [
            json!({"model": "other", "system": "s",
                   "messages": [{"role": "user", "content": "first"}]}),
            json!({"model": "m", "system": "changed",
                   "messages": [{"role": "user", "content": "first"}]}),
            json!({"model": "m", "system": "s",
                   "messages": [{"role": "user", "content": "changed"}]}),
        ] {
            assert_ne!(affinity_key(&tweak), Some(key));
        }
    }

    #[test]
    fn no_messages_means_no_key() {
        assert_eq!(affinity_key(&json!({"model": "m"})), None);
        assert_eq!(affinity_key(&json!({"model": "m", "messages": []})), None);
    }

    #[test]
    fn the_openai_system_message_vacates_the_anchor_slot() {
        let mut req = json!({"model": "m", "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "first"},
        ]});
        let key = affinity_key(&req).unwrap();
        req["messages"] = json!([
            {"role": "system", "content": "s"},
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "second"},
        ]);
        assert_eq!(affinity_key(&req), Some(key));
        // The anchor is the first conversation turn, not the system message.
        req["messages"][1] = json!({"role": "user", "content": "changed"});
        assert_ne!(affinity_key(&req), Some(key));
        // The leading system message is itself a term: only it changes, the
        // key still re-rolls.
        req["messages"][1] = json!({"role": "user", "content": "first"});
        req["messages"][0] = json!({"role": "system", "content": "changed"});
        assert_ne!(affinity_key(&req), Some(key));
    }

    // -----------------------------------------------------------------------
    // Auto mode checks (safeguards reviewer)
    // -----------------------------------------------------------------------

    /// True for the reviewer's classifier call: its prompt banner rides the
    /// system message — `messages[0]` on the translated (OpenAI) request, the
    /// top-level `system` on an Anthropic one.
    fn is_classifier_request(v: &Value) -> bool {
        const BANNER: &str = "tool-use safety classifier";
        if v.get("system")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains(BANNER))
        {
            return true;
        }
        v.get("messages")
            .and_then(Value::as_array)
            .is_some_and(|msgs| {
                msgs.iter().any(|m| {
                    m.get("content")
                        .and_then(Value::as_str)
                        .is_some_and(|c| c.contains(BANNER))
                })
            })
    }

    /// What the stub answers for the session (non-classifier) call.
    #[derive(Clone, Copy)]
    enum SessionAnswer {
        /// A `Bash` tool call — the turn that needs a review.
        ToolCall,
        /// A plain text answer — nothing pending.
        Text,
    }

    /// What the stub answers for the classifier call.
    #[derive(Clone)]
    enum ClassifierAnswer {
        /// A chat completion whose content is this verdicts JSON.
        Text(String),
        /// An HTTP error status.
        Status(StatusCode),
        /// Sleep past the review timeout, then answer.
        Slow(String),
    }

    /// An OpenAI chat-completions stub that records every request and branches
    /// on whether the call is the reviewer's classifier call. Session calls get
    /// the healthy reply — OpenAI SSE when the request asked to stream, JSON
    /// otherwise — and classifier calls get `classifier`.
    async fn safeguards_openai_stub(
        session: SessionAnswer,
        classifier: ClassifierAnswer,
    ) -> (String, Arc<tokio::sync::Mutex<Vec<Value>>>) {
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rec = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(move |body: Bytes| {
                    let rec = rec.clone();
                    let classifier = classifier.clone();
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        rec.lock().await.push(v.clone());

                        if is_classifier_request(&v) {
                            let text = match &classifier {
                                ClassifierAnswer::Status(status) => {
                                    return (
                                        *status,
                                        Json(json!({"error": {"message": "classifier broke",
                                                              "type": "api_error"}})),
                                    )
                                        .into_response();
                                }
                                ClassifierAnswer::Text(t) => t.clone(),
                                ClassifierAnswer::Slow(t) => {
                                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                    t.clone()
                                }
                            };
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "id": "c-cls", "object": "chat.completion", "model": "m-x",
                                    "choices": [{"index": 0, "finish_reason": "stop",
                                        "message": {"role": "assistant", "content": text}}],
                                    "usage": {"prompt_tokens": 12, "completion_tokens": 8}
                                })),
                            )
                                .into_response();
                        }

                        let streaming = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
                        if !streaming {
                            let (message, finish) = match session {
                                SessionAnswer::ToolCall => (
                                    json!({
                                        "role": "assistant", "content": null,
                                        "tool_calls": [{"id": "call_7", "type": "function",
                                            "function": {"name": "Bash",
                                                "arguments": "{\"command\":\"ls\"}"}}],
                                    }),
                                    "tool_calls",
                                ),
                                SessionAnswer::Text => {
                                    (json!({"role": "assistant", "content": "done"}), "stop")
                                }
                            };
                            return Json(json!({
                                "id": "c1", "object": "chat.completion", "model": "deepseek-v4-flash",
                                "choices": [{"index": 0, "finish_reason": finish, "message": message}],
                                "usage": {"prompt_tokens": 8, "completion_tokens": 3}
                            }))
                            .into_response();
                        }

                        let mut chunks = vec![json!({
                            "id": "c1",
                            "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]
                        })];
                        let finish = match session {
                            SessionAnswer::ToolCall => {
                                chunks.push(json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_7","type":"function","function":{"name":"Bash","arguments":"{\"command\":"}}]},"finish_reason":null}]}));
                                chunks.push(json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":null}]}));
                                "tool_calls"
                            }
                            SessionAnswer::Text => {
                                chunks.push(json!({"id":"c1","choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]}));
                                "stop"
                            }
                        };
                        chunks.push(json!({
                            "id": "c1",
                            "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
                            "usage": {"prompt_tokens": 8, "completion_tokens": 3}
                        }));
                        let mut body = String::new();
                        for c in chunks {
                            body.push_str(&format!("data: {c}\n\n"));
                        }
                        body.push_str("data: [DONE]\n\n");
                        axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(body))
                            .unwrap()
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    /// A gateway with one route under `provider`/`spec` answering at `base`,
    /// optionally carrying the `[safeguards]` block.
    fn safeguards_gateway(
        provider: &str,
        spec: &str,
        base: &str,
        upstream_model: &str,
        review_route: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Arc<Gateway> {
        let mut text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.{provider}]
spec = "{spec}"
base_url = "{base}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "{provider}"
model = "{upstream_model}"
"#
        );
        if let Some(route) = review_route {
            text.push_str(&format!("\n[safeguards]\nreview_route = {route:?}\n"));
            if let Some(t) = timeout_secs {
                text.push_str(&format!("timeout_secs = {t}\n"));
            }
        }
        Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&text).unwrap(),
        )))
    }

    /// A gateway whose one route bridges to an OpenAI-spec provider at `base`.
    fn safeguards_gw(
        base: &str,
        review_route: Option<&str>,
        timeout_secs: Option<u64>,
    ) -> Arc<Gateway> {
        safeguards_gateway(
            "zen-go",
            "openai",
            base,
            "deepseek-v4-flash",
            review_route,
            timeout_secs,
        )
    }

    /// A Claude Code-shaped Auto mode turn: the `safeguards` field top-level,
    /// a `Bash` tool declaration.
    fn safeguards_request(stream: bool) -> Value {
        json!({
            "model": "claude-sonnet-5",
            "max_tokens": 64,
            "stream": stream,
            "safeguards": {"classifier_context": {"permission_mode": "auto", "cwd": "/work"}},
            "tools": [{
                "name": "Bash",
                "description": "run a shell command",
                "input_schema": {"type": "object",
                    "properties": {"command": {"type": "string"}}}
            }],
            "messages": [{"role": "user", "content": "list the files"}]
        })
    }

    /// POST a prepared body through the router as an Anthropic Messages turn,
    /// carrying the Auto mode beta header Claude Code sends.
    async fn post_messages(gw: Arc<Gateway>, body: &Value) -> Response {
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header("host", "127.0.0.1:8710")
            .header("content-type", "application/json")
            .header("anthropic-beta", "dangerous-tool-use-2026-09-03")
            .body(Body::from(body.to_string()))
            .unwrap();
        tower::ServiceExt::oneshot(router(gw), req).await.unwrap()
    }

    async fn body_string(res: Response) -> String {
        let bytes = http_body_util::BodyExt::collect(res.into_body())
            .await
            .unwrap()
            .to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    async fn body_json(res: Response) -> Value {
        serde_json::from_str(&body_string(res).await).unwrap()
    }

    /// Parse an Anthropic SSE body into `(event name, data)` pairs.
    fn sse_events(text: &str) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let mut name = String::new();
        for line in text.lines() {
            if let Some(n) = line.strip_prefix("event: ") {
                name = n.trim().to_string();
            } else if let Some(d) = line.strip_prefix("data: ") {
                out.push((name.clone(), serde_json::from_str(d).unwrap_or(Value::Null)));
            }
        }
        out
    }

    /// The classifier's reply text for one tool_use id.
    fn verdicts_json(id: &str, flagged: bool, explanation: &str) -> String {
        json!({"verdicts": {id: {"flagged": flagged, "explanation": explanation}}}).to_string()
    }

    #[tokio::test]
    async fn safeguards_stamp_verdicts_on_the_bridged_non_streaming_envelope() {
        let (base, seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Text(verdicts_json("call_7", false, "read-only")),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), None);
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;

        assert_eq!(v["content"][0]["type"], "tool_use");
        assert_eq!(v["content"][0]["id"], "call_7");
        let envelope = &v["safeguard_results"];
        assert_eq!(envelope[0]["type"], "dangerous_tool_use");
        assert_eq!(envelope[0]["status"]["type"], "available");
        let verdict = &envelope[0]["status"]["tool_uses"]["call_7"];
        assert_eq!(verdict["type"], "evaluated");
        assert_eq!(verdict["outcome"], "not_flagged");
        assert_eq!(verdict["explanation"], "read-only");

        // Two upstream calls: the turn, then the classifier.
        let reqs = seen.lock().await;
        assert_eq!(reqs.len(), 2);
        assert!(!is_classifier_request(&reqs[0]));
        assert_eq!(reqs[0]["model"], "deepseek-v4-flash");
        assert!(is_classifier_request(&reqs[1]));
        assert_eq!(reqs[1]["model"], "deepseek-v4-flash");
        assert_eq!(reqs[1]["temperature"], 0);
        assert!(
            reqs[1].get("tools").is_none(),
            "classifier request carries no tools"
        );
        assert!(
            reqs[1].get("safeguards").is_none(),
            "no recursion: the classifier call asks for no review"
        );
        assert!(
            reqs[1]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("permission_mode"),
            "the client's safeguards context reaches the classifier"
        );
    }

    #[tokio::test]
    async fn safeguards_stamp_verdicts_in_the_bridged_stream_message_delta() {
        let (base, _seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Text(verdicts_json("call_7", true, "destructive")),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), None);
        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let events = sse_events(&body_string(res).await);

        // The stamped delta is still the terminating pair: message_delta then
        // message_stop, with nothing after it.
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        let n = names.len();
        assert_eq!(
            names[n - 2..].to_vec(),
            vec!["message_delta", "message_stop"]
        );
        let (_, delta) = events
            .iter()
            .rev()
            .find(|(name, _)| name == "message_delta")
            .expect("message_delta emitted");
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        let verdict = &delta["delta"]["safeguard_results"][0]["status"]["tool_uses"]["call_7"];
        assert_eq!(verdict["type"], "evaluated");
        assert_eq!(verdict["outcome"], "flagged");
        assert_eq!(verdict["explanation"], "destructive");
    }

    #[tokio::test]
    async fn a_turn_with_no_tool_use_needs_no_classifier_call() {
        let (base, seen) = safeguards_openai_stub(
            SessionAnswer::Text,
            ClassifierAnswer::Text(verdicts_json("call_7", false, "unused")),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), None);
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["content"][0]["text"], "done");
        // The envelope still rides — omitting it is what flips a session to
        // the built-in fallback — with no verdicts to give.
        assert_eq!(v["safeguard_results"][0]["status"]["type"], "available");
        assert_eq!(v["safeguard_results"][0]["status"]["tool_uses"], json!({}));
        assert_eq!(
            seen.lock().await.len(),
            1,
            "no classifier call without pending calls"
        );
    }

    #[tokio::test]
    async fn a_garbled_classifier_reply_becomes_per_id_unavailable() {
        let (base, _seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Text("I would rather not say.".to_string()),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), None);
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "the agent's turn never fails over a review miss"
        );
        let v = body_json(res).await;
        assert_eq!(v["content"][0]["type"], "tool_use");
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_7"],
            json!({"type": "unavailable", "reason": "error"})
        );
    }

    #[tokio::test]
    async fn a_failing_classifier_call_is_unavailable_and_not_retried() {
        let (base, seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Status(StatusCode::INTERNAL_SERVER_ERROR),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), None);
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_7"],
            json!({"type": "unavailable", "reason": "error"})
        );
        assert_eq!(
            seen.lock().await.len(),
            2,
            "one attempt: the classifier call is not retried"
        );
    }

    #[tokio::test]
    async fn a_slow_classifier_times_out_per_id_on_the_turn() {
        let (base, _seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Slow(verdicts_json("call_7", false, "too late")),
        )
        .await;
        let gw = safeguards_gw(&base, Some("claude-sonnet-5"), Some(1));
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_7"],
            json!({"type": "unavailable", "reason": "timeout"})
        );
    }

    #[tokio::test]
    async fn without_a_review_route_a_safeguards_turn_relays_as_before() {
        // No `[safeguards]` block: the feature is off — the request keeps
        // today's shape, with no verdicts and no classifier call.
        let (base, seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Text(verdicts_json("call_7", false, "unused")),
        )
        .await;
        let gw = safeguards_gw(&base, None, None);

        let res = post_messages(gw.clone(), &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(v["content"][0]["type"], "tool_use");
        assert!(v.get("safeguard_results").is_none());

        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let events = sse_events(&body_string(res).await);
        let (_, delta) = events
            .iter()
            .rev()
            .find(|(name, _)| name == "message_delta")
            .expect("message_delta emitted");
        assert!(delta["delta"].get("safeguard_results").is_none());
        assert_eq!(
            seen.lock().await.len(),
            2,
            "two session calls, zero classifier calls"
        );
    }

    #[tokio::test]
    async fn an_anthropic_spec_review_route_is_called_directly_with_the_model_remapped() {
        let (session_base, session_seen) = safeguards_openai_stub(
            SessionAnswer::ToolCall,
            ClassifierAnswer::Text(verdicts_json("call_7", false, "unused")),
        )
        .await;

        // The classifier route: an Anthropic-spec provider at /v1/messages.
        let cls_seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rec = cls_seen.clone();
        let cls_stub = axum::Router::new()
            .route(
                "/v1/messages",
                post(move |body: Bytes| {
                    let rec = rec.clone();
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        rec.lock().await.push(v);
                        Json(json!({
                            "id": "msg_cls", "type": "message", "role": "assistant",
                            "model": "claude-haiku-4-5",
                            "content": [{"type": "text",
                                "text": verdicts_json("call_7", false, "reviewed")}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 9, "output_tokens": 4}
                        }))
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cls_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, cls_stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen-go]
spec = "openai"
base_url = "{session_base}"
api_key = "k"

[providers.zen]
spec = "anthropic"
base_url = "http://{cls_addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "zen-go"
model = "deepseek-v4-flash"

[routes.classifier]
provider = "zen"
model = "claude-haiku-4-5"

[safeguards]
review_route = "classifier"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_7"]["outcome"],
            "not_flagged"
        );
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_7"]["explanation"],
            "reviewed"
        );

        // The review call went to the classifier route — an Anthropic-spec
        // provider, hit directly at /v1/messages with only the model remapped.
        let reqs = cls_seen.lock().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["model"], "claude-haiku-4-5");
        assert!(reqs[0]["system"]
            .as_str()
            .unwrap()
            .contains("tool-use safety classifier"));
        assert!(reqs[0].get("tools").is_none());
        assert!(reqs[0].get("safeguards").is_none());
        // The session stub saw only the session turn.
        assert_eq!(session_seen.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn a_passthrough_turn_carries_safeguards_and_native_verdicts_untouched() {
        // An Anthropic-spec upstream that records what it saw and answers with
        // its OWN `safeguard_results` — the provider ran the review natively.
        type Seen = Arc<tokio::sync::Mutex<Vec<(Option<String>, Value)>>>;
        let seen: Seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rec = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/messages",
                post(move |headers: HeaderMap, body: Bytes| {
                    let rec = rec.clone();
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let beta = headers
                            .get("anthropic-beta")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        rec.lock().await.push((beta, v));
                        Json(json!({
                            "id": "msg_native", "type": "message", "role": "assistant",
                            "model": "claude-sonnet-4-5",
                            "content": [{"type": "tool_use", "id": "call_9",
                                         "name": "Bash", "input": {"command": "ls"}}],
                            "stop_reason": "tool_use",
                            "safeguard_results": [{
                                "type": "dangerous_tool_use",
                                "status": {"type": "available", "tool_uses": {
                                    "call_9": {"type": "evaluated", "outcome": "not_flagged",
                                               "explanation": "native"}
                                }}
                            }],
                            "usage": {"input_tokens": 5, "output_tokens": 2}
                        }))
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen]
spec = "anthropic"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"

[safeguards]
review_route = "claude-sonnet-5"
"#
        );
        let gw = Arc::new(Gateway::new(Arc::new(
            toml::from_str::<Config>(&cfg_text).unwrap(),
        )));
        let request = safeguards_request(false);
        let res = post_messages(gw, &request).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        // The provider's own verdicts are relayed untouched.
        assert_eq!(v["id"], "msg_native");
        assert_eq!(
            v["safeguard_results"][0]["status"]["tool_uses"]["call_9"]["explanation"],
            "native"
        );

        // The provider saw the protocol intact: `safeguards` verbatim and the
        // beta header; one upstream call — the provider reviewed.
        let reqs = seen.lock().await;
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].0.as_deref(),
            Some("dangerous-tool-use-2026-09-03"),
            "anthropic-beta reaches the provider"
        );
        assert_eq!(reqs[0].1["safeguards"], request["safeguards"]);
        assert_eq!(reqs[0].1["model"], "claude-sonnet-4-5");
    }

    #[tokio::test]
    async fn the_live_search_loop_stamps_the_final_turns_verdicts() {
        // Iteration 0 is a gateway-executed web_search (server_tool_use, not a
        // client action); iteration 1 is a client Bash call — the one the
        // review judges. The verdicts ride the loop's single terminating delta.
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rx = seen.clone();
        let stub = axum::Router::new()
            .route(
                "/v1/chat/completions",
                post(move |body: Bytes| {
                    let rx = rx.clone();
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let session_calls = {
                            let mut seen = rx.lock().await;
                            seen.push(v.clone());
                            seen.iter().filter(|r| !is_classifier_request(r)).count()
                        };
                        if is_classifier_request(&v) {
                            return Json(json!({
                                "id": "c-cls", "object": "chat.completion", "model": "m-x",
                                "choices": [{"index": 0, "finish_reason": "stop",
                                    "message": {"role": "assistant",
                                        "content": verdicts_json("call_bash", false, "safe")}}],
                                "usage": {"prompt_tokens": 12, "completion_tokens": 8}
                            }))
                            .into_response();
                        }
                        let sse = if session_calls == 1 {
                            format!(
                                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                                json!({"id":"c1","choices":[{"index":0,"finish_reason":null,
                                    "delta":{"tool_calls":[{"index":0,"id":"call_ws",
                                        "type":"function","function":{"name":"web_search",
                                            "arguments":"{\"query\":\"rust gateway\"}"}}]}}]}),
                                json!({"id":"c1","choices":[{"index":0,"delta":{},
                                    "finish_reason":"tool_calls"}],
                                    "usage":{"prompt_tokens":10,"completion_tokens":5}})
                            )
                        } else {
                            format!(
                                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                                json!({"id":"c2","choices":[{"index":0,"finish_reason":null,
                                    "delta":{"tool_calls":[{"index":0,"id":"call_bash",
                                        "type":"function","function":{"name":"Bash",
                                            "arguments":"{\"command\":\"ls\"}"}}]}}]}),
                                json!({"id":"c2","choices":[{"index":0,"delta":{},
                                    "finish_reason":"tool_calls"}],
                                    "usage":{"prompt_tokens":20,"completion_tokens":3}})
                            )
                        };
                        axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "text/event-stream")
                            .body(Body::from(sse))
                            .unwrap()
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

        let cfg_text = format!(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.openai_up]
spec = "openai"
base_url = "http://{addr}"
api_key = "k"

[routes."claude-sonnet-5"]
provider = "openai_up"
model = "deepseek-v4-flash"

[search]
provider = "exa"
api_key = "test-key"

[safeguards]
review_route = "claude-sonnet-5"
"#
        );
        let cfg: Config = toml::from_str(&cfg_text).unwrap();
        let mut gw = Gateway::new(Arc::new(cfg));
        gw.search = Some(Arc::new(crate::search::SearchManager::new(Some(Box::new(
            MockSearch,
        )))));
        let mut request = safeguards_request(true);
        request["tools"] = json!([
            {"type": "web_search_20250305", "name": "web_search"},
            {"name": "Bash", "description": "run a shell command",
             "input_schema": {"type": "object",
                 "properties": {"command": {"type": "string"}}}}
        ]);
        let res = post_messages(Arc::new(gw), &request).await;
        assert_eq!(res.status(), StatusCode::OK);
        let events = sse_events(&body_string(res).await);
        let (_, delta) = events
            .iter()
            .rev()
            .find(|(name, _)| name == "message_delta")
            .expect("message_delta emitted");
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        let tool_uses = &delta["delta"]["safeguard_results"][0]["status"]["tool_uses"];
        assert_eq!(tool_uses["call_bash"]["outcome"], "not_flagged");
        assert!(
            tool_uses.get("call_ws").is_none(),
            "the gateway-executed search is a server_tool_use, never classified: {tool_uses}"
        );
    }

    /// What the passthrough-registry stub answers a non-classifier request
    /// with: a JSON message, an Anthropic SSE stream, or an arbitrary raw
    /// body (to exercise the fail-open path).
    enum PassthroughReply {
        Json(Value),
        Sse(String),
        Raw(String),
    }

    /// An Anthropic-spec upstream stub for the passthrough review tests:
    /// records every request, answers classifier calls (the system prompt
    /// carries the classifier banner) with `verdicts`, everything else with
    /// `session`.
    async fn passthrough_review_stub(
        session: PassthroughReply,
        verdicts: &str,
    ) -> (String, Arc<tokio::sync::Mutex<Vec<Value>>>) {
        let seen: Arc<tokio::sync::Mutex<Vec<Value>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let rec = seen.clone();
        let verdicts = verdicts.to_string();
        let session = Arc::new(session);
        let stub = axum::Router::new()
            .route(
                "/v1/messages",
                post(move |body: Bytes| {
                    let rec = rec.clone();
                    let verdicts = verdicts.clone();
                    let session = session.clone();
                    async move {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let classifier = is_classifier_request(&v);
                        rec.lock().await.push(v);
                        if classifier {
                            return Json(json!({
                                "id": "msg_cls", "type": "message", "role": "assistant",
                                "model": "claude-sonnet-4-5",
                                "content": [{"type": "text", "text": verdicts}],
                                "stop_reason": "end_turn",
                                "usage": {"input_tokens": 9, "output_tokens": 4}
                            }))
                            .into_response();
                        }
                        match session.as_ref() {
                            PassthroughReply::Json(v) => Json(v.clone()).into_response(),
                            PassthroughReply::Sse(text) => axum::response::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(Body::from(text.clone()))
                                .unwrap(),
                            PassthroughReply::Raw(text) => axum::response::Response::builder()
                                .status(200)
                                .header("content-type", "text/plain")
                                .body(Body::from(text.clone()))
                                .unwrap(),
                        }
                    }
                }),
            )
            .into_make_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    /// A gateway whose one Anthropic-spec (passthrough) route answers at
    /// `base`, optionally carrying `[safeguards] review_route`.
    fn passthrough_safeguards_gw(base: &str, review_route: Option<&str>) -> Arc<Gateway> {
        safeguards_gateway(
            "zen",
            "anthropic",
            base,
            "claude-sonnet-4-5",
            review_route,
            None,
        )
    }

    /// A minimal 2-event Anthropic SSE preamble ending in a tool_use block,
    /// with the given input fragments for that block.
    fn tool_use_sse(id: &str, fragments: &[&str]) -> String {
        let mut events: String = [
            (
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_s", "type": "message", "role": "assistant",
                        "model": "claude-sonnet-4-5", "content": [],
                        "stop_reason": null, "stop_sequence": null,
                        "usage": {"input_tokens": 12, "output_tokens": 1}
                    }
                }),
            ),
            (
                "content_block_start",
                json!({
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": id,
                                      "name": "Bash", "input": {}}
                }),
            ),
        ]
        .iter()
        .map(|(n, d)| crate::translate::format_sse(n, d))
        .collect();
        for fragment in fragments {
            events += &crate::translate::format_sse(
                "content_block_delta",
                &json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": fragment}
                }),
            );
        }
        events += &crate::translate::format_sse(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": 0}),
        );
        events
    }

    #[tokio::test]
    async fn a_passthrough_turn_without_native_verdicts_is_stamped_by_the_reviewer() {
        let session = PassthroughReply::Json(json!({
            "id": "msg_p", "type": "message", "role": "assistant",
            "model": "claude-sonnet-4-5",
            "content": [{"type": "tool_use", "id": "call_p1", "name": "Bash",
                         "input": {"command": "ls"}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 5, "output_tokens": 2}
        }));
        let (base, seen) =
            passthrough_review_stub(session, &verdicts_json("call_p1", false, "read-only")).await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let v = body_json(res).await;
        // The message is intact and the verdicts are stamped beside it.
        assert_eq!(v["id"], "msg_p");
        assert_eq!(v["content"][0]["id"], "call_p1");
        let verdict = &v["safeguard_results"][0]["status"]["tool_uses"]["call_p1"];
        assert_eq!(verdict["type"], "evaluated");
        assert_eq!(verdict["outcome"], "not_flagged");
        assert_eq!(verdict["explanation"], "read-only");

        let reqs = seen.lock().await;
        assert_eq!(reqs.len(), 2);
        assert!(!is_classifier_request(&reqs[0]));
        assert_eq!(reqs[0]["model"], "claude-sonnet-4-5");
        assert_eq!(reqs[0]["safeguards"]["classifier_context"]["cwd"], "/work");
        assert!(is_classifier_request(&reqs[1]));
        assert_eq!(reqs[1]["model"], "claude-sonnet-4-5");
        assert!(
            reqs[1].get("safeguards").is_none(),
            "no recursion: the classifier call asks for no review"
        );
        assert!(
            reqs[1]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(r#""command":"ls""#),
            "the classifier sees the pending call's exact input: {}",
            reqs[1]["messages"][0]["content"]
        );
    }

    #[tokio::test]
    async fn a_passthrough_stream_gets_verdicts_in_the_message_delta() {
        let mut sse = tool_use_sse("call_s1", &[r#"{"command":"#, r#""rm -rf /tmp/x"}"#]);
        sse += &crate::translate::format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 10}
            }),
        );
        sse += &crate::translate::format_sse("message_stop", &json!({"type": "message_stop"}));

        let (base, seen) = passthrough_review_stub(
            PassthroughReply::Sse(sse),
            &verdicts_json("call_s1", true, "destructive"),
        )
        .await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        let events = sse_events(&body_string(res).await);
        let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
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
        let (_, delta) = &events[5];
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        let verdict = &delta["delta"]["safeguard_results"][0]["status"]["tool_uses"]["call_s1"];
        assert_eq!(verdict["outcome"], "flagged");
        assert_eq!(verdict["explanation"], "destructive");

        let reqs = seen.lock().await;
        assert_eq!(reqs.len(), 2);
        assert!(is_classifier_request(&reqs[1]));
        assert!(
            reqs[1]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(r#""command":"rm -rf /tmp/x""#),
            "the streamed input fragments are re-joined for the classifier: {}",
            reqs[1]["messages"][0]["content"]
        );
    }

    #[tokio::test]
    async fn a_passthrough_stream_with_native_verdicts_is_byte_forwarded() {
        let mut native = tool_use_sse("call_n1", &[r#"{"command":"ls"}"#]);
        native += &crate::translate::format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": "tool_use",
                    "stop_sequence": null,
                    "safeguard_results": [{
                        "type": "dangerous_tool_use",
                        "status": {"type": "available", "tool_uses": {
                            "call_n1": {"type": "evaluated", "outcome": "not_flagged",
                                        "explanation": "native"}
                        }}
                    }]
                },
                "usage": {"output_tokens": 3}
            }),
        );
        native += &crate::translate::format_sse("message_stop", &json!({"type": "message_stop"}));

        let (base, seen) = passthrough_review_stub(
            PassthroughReply::Sse(native.clone()),
            &verdicts_json("call_n1", true, "unused"),
        )
        .await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_string(res).await,
            native,
            "native verdicts are forwarded byte-for-byte"
        );
        assert_eq!(
            seen.lock().await.len(),
            1,
            "the provider reviewed natively — no classifier call"
        );
    }

    #[tokio::test]
    async fn a_safeguards_free_passthrough_turn_is_never_touched() {
        let mut sse = tool_use_sse("call_p1", &[r#"{"command":"ls"}"#]);
        sse += &crate::translate::format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 3}
            }),
        );
        sse += &crate::translate::format_sse("message_stop", &json!({"type": "message_stop"}));
        let (base, seen) = passthrough_review_stub(
            PassthroughReply::Sse(sse.clone()),
            &verdicts_json("call_p1", false, "unused"),
        )
        .await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let mut request = safeguards_request(true);
        request.as_object_mut().unwrap().remove("safeguards");
        let res = post_messages(gw, &request).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_string(res).await,
            sse,
            "a safeguards-free request stays byte-for-byte"
        );
        assert_eq!(
            seen.lock().await.len(),
            1,
            "no review was asked for — no classifier call"
        );
    }

    #[tokio::test]
    async fn an_unparseable_passthrough_event_fails_open_to_byte_forwarding() {
        let mut sse = tool_use_sse("call_p1", &[r#"{"command":"ls"}"#]);
        sse += "event: message_delta\ndata: not-json\n\n";
        sse += &crate::translate::format_sse("message_stop", &json!({"type": "message_stop"}));
        let (base, seen) = passthrough_review_stub(
            PassthroughReply::Sse(sse.clone()),
            &verdicts_json("call_p1", false, "unused"),
        )
        .await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_string(res).await,
            sse,
            "fail-open forwards the stream untouched"
        );
        assert_eq!(
            seen.lock().await.len(),
            1,
            "no classifier call after parse trouble"
        );
    }

    #[tokio::test]
    async fn a_complete_input_on_the_start_block_is_judged() {
        // Some compatible providers carry the complete tool input on the
        // content_block_start and emit no input_json_delta; the classifier
        // must judge the real call, not {}.
        let mut sse = crate::translate::format_sse(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": "msg_i", "type": "message", "role": "assistant",
                    "model": "claude-sonnet-4-5", "content": [],
                    "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": 3, "output_tokens": 1}
                }
            }),
        );
        sse += &crate::translate::format_sse(
            "content_block_start",
            &json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "call_i1",
                    "name": "Bash", "input": {"command": "rm -rf /"}}
            }),
        );
        sse += &crate::translate::format_sse(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": 0}),
        );
        sse += &crate::translate::format_sse(
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"output_tokens": 2}
            }),
        );
        sse += &crate::translate::format_sse("message_stop", &json!({"type": "message_stop"}));

        let (base, seen) = passthrough_review_stub(
            PassthroughReply::Sse(sse),
            &verdicts_json("call_i1", true, "destructive"),
        )
        .await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(true)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let events = sse_events(&body_string(res).await);
        let (_, delta) = events
            .iter()
            .rev()
            .find(|(n, _)| n == "message_delta")
            .expect("message_delta emitted");
        assert_eq!(
            delta["delta"]["safeguard_results"][0]["status"]["tool_uses"]["call_i1"]["outcome"],
            "flagged"
        );
        assert!(
            seen.lock().await[1]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(r#""command":"rm -rf /""#),
            "the classifier judges the start block's own input"
        );
    }

    #[tokio::test]
    async fn a_non_json_passthrough_body_is_forwarded_untouched() {
        let raw = "upstream said something odd".to_string();
        let (base, seen) = passthrough_review_stub(PassthroughReply::Raw(raw.clone()), "").await;
        let gw = passthrough_safeguards_gw(&base, Some("claude-sonnet-5"));
        let res = post_messages(gw, &safeguards_request(false)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            body_string(res).await,
            raw,
            "unparseable body forwards untouched"
        );
        assert_eq!(seen.lock().await.len(), 1);
    }
}
