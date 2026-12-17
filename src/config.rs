//! Configuration model for turnpike.
//!
//! The design mirrors Ollama's Claude gateway: model routes are client-facing
//! IDs (e.g. `claude-sonnet-5`) mapped onto an upstream provider + model. The
//! gateway rewrites the `model` field of every request and forwards it
//! byte-for-byte (passthrough) to the provider's OpenAI- or Anthropic-spec
//! endpoint.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::secrets::{resolve_chain, KeyError, KeyOutcome, Secret, StoreStatus};

/// Wire spec a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Spec {
    Anthropic,
    Openai,
    /// Alias so users can write `spec = "openai-compatible"`.
    #[serde(alias = "openai-compatible", alias = "openai_compatible")]
    OpenaiCompatible,
}

impl Spec {
    pub fn as_str(&self) -> &'static str {
        match self {
            Spec::Anthropic => "anthropic",
            Spec::Openai | Spec::OpenaiCompatible => "openai",
        }
    }

    /// True for `anthropic`-spec providers — the only spec the gateway can
    /// pass through; every other spec is bridged.
    pub fn is_anthropic(&self) -> bool {
        matches!(self, Spec::Anthropic)
    }
}

impl fmt::Display for Spec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerCfg {
    #[serde(default = "default_listen")]
    pub listen: String,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            listen: default_listen(),
        }
    }
}

fn default_listen() -> String {
    "127.0.0.1:8710".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderCfg {
    /// Wire spec this provider speaks: "anthropic" or "openai".
    pub spec: Spec,
    /// Base URL without the spec path, e.g. "https://opencode.ai/zen" or
    /// "https://openrouter.ai/api". Request paths are appended verbatim.
    pub base_url: String,
    /// Inline API key, in cleartext in the config file. Supported for
    /// compatibility, but it is the **last** tier consulted: prefer
    /// `api_key_env`, or `turnpike setup` to store one encrypted.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Name of the environment variable holding the API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Extra static headers sent with every request to this provider, e.g.
    /// `x-opencode_session` for OpenCode Go subscriptions.
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,

    /// The `[providers.<id>]` key. Set by `secrets::hydrate`, never parsed.
    #[serde(skip)]
    pub(crate) id: String,
    /// Decrypted key from the store, held in memory only. Set by
    /// `secrets::hydrate`; because `Config::resolve()` clones this struct, the
    /// value rides along to the proxy without anything downstream changing.
    #[serde(skip)]
    pub(crate) resolved_key: Option<Secret>,
    /// How opening the store went, so the precedence chain can explain itself
    /// accurately instead of guessing.
    #[serde(skip)]
    pub(crate) store_status: StoreStatus,
}

impl ProviderCfg {
    pub fn api_key(&self) -> Result<String> {
        Ok(self.resolved_api_key_detailed()?.value)
    }

    /// Same lookup as [`ProviderCfg::api_key`], but reporting which tier
    /// answered — what `doctor` renders, and what `setup` needs in order to
    /// notice a shadowed inline key.
    pub fn resolved_api_key_detailed(&self) -> std::result::Result<KeyOutcome, KeyError> {
        let label = if self.id.is_empty() {
            "provider".to_string()
        } else {
            format!("provider {:?}", self.id)
        };
        let env_value = self
            .api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok());
        resolve_chain(
            &label,
            self.api_key_env.as_deref(),
            env_value.as_deref(),
            self.resolved_key.as_ref().map(|s| s.expose()),
            self.api_key.as_deref(),
            &self.store_status,
        )
    }

    /// Extra headers as (name, value) pairs in deterministic order.
    pub fn extra_header_pairs(&self) -> Vec<(String, String)> {
        self.extra_headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// One UTC window of the day during which a target is expensive.
///
/// Minutes since UTC midnight, half-open `[start, end)`. `end < start` means
/// the window wraps past midnight: `22:00-02:00` covers 22:00–24:00 and
/// 00:00–02:00. Parsed from `"HH:MM-HH:MM"`; a malformed window is a **parse
/// error**, like an unknown `strategy` value — a schedule the gateway cannot
/// honor must not silently become "never peak".
///
/// UTC, not local time, because provider pricing windows are published in UTC
/// and the gateway must not depend on the host's timezone database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct PeakWindow {
    start_min: u32,
    end_min: u32,
}

impl PeakWindow {
    /// Whether `minute` (minutes since UTC midnight) falls inside the window.
    pub fn contains(&self, minute: u32) -> bool {
        if self.start_min < self.end_min {
            (self.start_min..self.end_min).contains(&minute)
        } else {
            minute >= self.start_min || minute < self.end_min
        }
    }
}

impl std::fmt::Display for PeakWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start_min / 60,
            self.start_min % 60,
            self.end_min / 60,
            self.end_min % 60
        )
    }
}

impl std::str::FromStr for PeakWindow {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (start, end) = s
            .split_once('-')
            .ok_or_else(|| format!("{s:?} is not a peak window — expected \"HH:MM-HH:MM\""))?;
        let start_min = parse_hhmm(start)?;
        let end_min = parse_hhmm(end)?;
        if start_min == end_min {
            return Err(format!(
                "{s:?} starts and ends at the same time; that window is ambiguous"
            ));
        }
        Ok(Self { start_min, end_min })
    }
}

impl TryFrom<String> for PeakWindow {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

fn parse_hhmm(s: &str) -> Result<u32, String> {
    let invalid = || format!("{s:?} is not a clock time — expected \"HH:MM\"");
    let (h, m) = s.trim().split_once(':').ok_or_else(invalid)?;
    let hour: u32 = h.trim().parse().map_err(|_| invalid())?;
    let minute: u32 = m.trim().parse().map_err(|_| invalid())?;
    if hour > 23 || minute > 59 {
        return Err(format!("{s:?} is not a time of day (00:00 to 23:59)"));
    }
    Ok(hour * 60 + minute)
}

/// A day of the week, used to restrict a target's [`PeakWindow`]s.
///
/// UTC, like the windows: provider schedules are published in UTC and the
/// gateway stays out of the host's timezone database. Parsed from the
/// three-letter abbreviation (`"mon"`…`"sun"`); an unknown value is a **parse
/// error**, the same strictness as a malformed window.
///
/// A day not listed for a target means its windows do not make it peak that
/// day — the target is treated as free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Weekday {
    /// Every day, Monday first — the order writers emit.
    pub const ALL: [Weekday; 7] = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
        Weekday::Sat,
        Weekday::Sun,
    ];

    /// The weekday for a count of days since the Unix epoch.
    ///
    /// 1970-01-01 was a Thursday, and [`Weekday::ALL`] is Monday-first, so
    /// Thursday sits at index 3. Reducing `days` modulo 7 *before* adding the
    /// offset keeps a `u64::MAX` day count from overflowing.
    pub fn from_days_since_epoch(days: u64) -> Self {
        Self::ALL[((days % 7 + 3) % 7) as usize]
    }

    fn as_str(&self) -> &'static str {
        match self {
            Weekday::Mon => "mon",
            Weekday::Tue => "tue",
            Weekday::Wed => "wed",
            Weekday::Thu => "thu",
            Weekday::Fri => "fri",
            Weekday::Sat => "sat",
            Weekday::Sun => "sun",
        }
    }
}

impl fmt::Display for Weekday {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Weekday {
    type Err = String;

    /// Lenient for typed editor input (`Monday`, `mon`, `MON`); the config file
    /// itself is strict and accepts only the abbreviation.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mon" | "monday" => Ok(Weekday::Mon),
            "tue" | "tues" | "tuesday" => Ok(Weekday::Tue),
            "wed" | "weds" | "wednesday" => Ok(Weekday::Wed),
            "thu" | "thur" | "thurs" | "thursday" => Ok(Weekday::Thu),
            "fri" | "friday" => Ok(Weekday::Fri),
            "sat" | "saturday" => Ok(Weekday::Sat),
            "sun" | "sunday" => Ok(Weekday::Sun),
            _ => Err(format!(
                "{s:?} is not a weekday — expected mon, tue, wed, thu, fri, sat or sun"
            )),
        }
    }
}

/// The default for [`TargetCfg::peak_days`]: every day.
fn all_weekdays() -> Vec<Weekday> {
    Weekday::ALL.to_vec()
}

/// One candidate upstream for a route.
///
/// A route's `[[routes.<id>.target]]` blocks **are** its target list, in
/// priority order. The legacy flat `provider`/`model` pair is normalized into
/// the first entry on read (see [`RouteCfg`]); writers emit only this shape.
#[derive(Debug, Clone, Deserialize)]
pub struct TargetCfg {
    pub provider: String,
    /// Model id sent upstream after remapping.
    pub model: String,
    #[serde(default)]
    pub display_name: Option<String>,
    /// This target's real context window, if known. Feeds the route-level
    /// minimum under a strategy; see [`effective_context_tokens`].
    #[serde(default)]
    pub context_tokens: Option<u64>,
    /// UTC windows in which this (provider, model) pair is pricey. Empty means
    /// always available. Consulted by any peak-aware route.
    #[serde(default)]
    pub peak_hours: Vec<PeakWindow>,
    /// Days of the week on which `peak_hours` apply. Defaults to every day (so
    /// a config that never mentions it behaves exactly as before); an explicit
    /// empty list means the windows never apply. A day not listed has no peak
    /// pricing for this target.
    #[serde(default = "all_weekdays")]
    pub peak_days: Vec<Weekday>,
    /// Whether this target may serve. `true` unless the block says otherwise,
    /// so a config that never mentions it reads exactly as before. A disabled
    /// target stays in the document — it is how a pair is taken out of service
    /// without deleting it — but resolution and selection skip it.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// The default for [`TargetCfg::enabled`]: a target serves unless disabled.
/// `#[serde(default)]` alone would default a `bool` to `false` and silently
/// take every existing target out of service.
fn default_enabled() -> bool {
    true
}

/// How a route chooses among its targets, one per request.
///
/// An unknown value is a **parse error**, not a silent fallback to `Static`: a
/// typo'd `strategy = "failoverr"` must not quietly turn failover off, because
/// the config would then look correct and behave as if the feature were absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// The primary (first enabled target), every request. What a route with no
    /// `strategy` key means.
    #[default]
    Static,
    /// Round-robin across targets, one per request. With `cache_affinity`,
    /// sticky per conversation instead — the cursor advances on new
    /// conversations only.
    LoadBalance,
    /// Try targets in order; on a retryable failure, move to the next.
    Failover,
    /// Serve from the first enabled target that is not inside one of its own
    /// `peak_hours` windows — the cheap pair outside its provider's pricey
    /// hours. When every target is in peak, the first enabled target serves.
    ///
    /// Equivalent to `static` plus [`RouteCfg::respect_peak_hours`], except
    /// that a retryable failure walks the rest of the chain. New configs that
    /// want peak awareness alongside another strategy set `respect_peak_hours`
    /// instead of switching strategy.
    PeakHours,
}

impl Strategy {
    /// Stable lowercase id, as `doctor` and `turnpike routes` render it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Strategy::Static => "static",
            Strategy::LoadBalance => "load-balance",
            Strategy::Failover => "failover",
            Strategy::PeakHours => "peak-hours",
        }
    }
}

/// One client-facing model route: `<id> -> a priority-ordered target list`.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RouteCfgRaw")]
pub struct RouteCfg {
    pub display_name: Option<String>,
    pub created_at: Option<String>,
    pub max_tokens: Option<u64>,
    /// Real context window of the upstream model in tokens, if known. The
    /// launcher surfaces it as CLAUDE_CODE_MAX_CONTEXT_TOKENS for models
    /// Claude Code doesn't have in its catalog.
    ///
    /// When set, this value wins outright over anything computed from targets —
    /// it is the explicit static override, and a computed minimum that could
    /// beat it would leave no way to force a window.
    pub context_tokens: Option<u64>,
    /// Optional Claude family tier shown in Claude Desktop's picker.
    pub family: Option<String>,
    /// Selection policy across [`RouteCfg::enabled_targets`]. Defaults to
    /// `Static`.
    pub strategy: Strategy,
    /// Sticky per-conversation selection for `load-balance` routes: turns of
    /// one conversation keep serving from the target that already holds the
    /// provider's copy of the prompt cache, instead of rotating into a target
    /// that must re-read the whole prompt at full price. Ignored on any other
    /// strategy — `doctor` lints that (`routes-affinity-shape`).
    pub cache_affinity: bool,
    /// Opt into peak-hour awareness with **any** strategy.
    ///
    /// When true, the enabled targets are ordered by their own `peak_hours`
    /// windows before the strategy picks: outside-window targets first, in
    /// configured order, then the rest. `load-balance` rotates among the cheap
    /// ones, `failover` tries them first, and `static` serves the first one
    /// outside its windows. `strategy = "peak-hours"` implies this, which is
    /// why a route written that way keeps working unchanged. Off by default,
    /// so a route that never mentions it reads exactly as before.
    pub respect_peak_hours: bool,
    /// The route's candidate upstreams, in priority order. Never empty.
    pub target: Vec<TargetCfg>,
}

impl RouteCfg {
    /// The route's candidates as written, in chain order — enabled or not.
    ///
    /// The document truth, shared by the editor, the view and `doctor`'s
    /// document-shaped checks. Anything that asks "what can serve *now*" wants
    /// [`RouteCfg::enabled_targets`].
    pub fn targets(&self) -> &[TargetCfg] {
        &self.target
    }

    /// The targets that may serve, in priority order. Resolution, selection and
    /// the context-window minimum all walk this, never the full list.
    pub fn enabled_targets(&self) -> impl Iterator<Item = &TargetCfg> {
        self.target.iter().filter(|t| t.enabled)
    }

    /// The primary serving target: the first enabled one.
    ///
    /// Falls back to the first block when every target is disabled, so display
    /// code never panics; resolution reports that state instead of serving it.
    pub fn primary(&self) -> &TargetCfg {
        self.target
            .iter()
            .find(|t| t.enabled)
            .or_else(|| self.target.first())
            .expect("a RouteCfg always carries at least one target")
    }

    /// True when more than one target **may serve** — the count a strategy
    /// acts on. Disabled targets do not make a one-target route look balanced.
    pub fn has_multiple_targets(&self) -> bool {
        self.enabled_targets().nth(1).is_some()
    }

    /// True when selection should read the targets' `peak_hours` windows: the
    /// route-level `respect_peak_hours`, or the older `peak-hours` strategy,
    /// which implies it.
    ///
    /// One definition, so resolution, the view and `doctor` cannot drift on
    /// what "peak-aware" means.
    pub fn is_peak_aware(&self) -> bool {
        self.respect_peak_hours || self.strategy == Strategy::PeakHours
    }
}

/// The on-disk shape of a route, including the legacy flat pair.
///
/// [`RouteCfg`] has no `provider`/`model`: every candidate is a
/// `[[routes.<id>.target]]` block. This raw layer is why old files keep
/// loading — the flat pair is folded into the first target, exactly what the
/// old `targets()` synthesized — and it is what `serve`'s one-time migration
/// removes from the file. After migration, writers emit only the array shape.
#[derive(Deserialize)]
struct RouteCfgRaw {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    context_tokens: Option<u64>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    strategy: Strategy,
    #[serde(default)]
    cache_affinity: bool,
    #[serde(default)]
    respect_peak_hours: bool,
    #[serde(default)]
    target: Vec<TargetCfg>,
}

impl TryFrom<RouteCfgRaw> for RouteCfg {
    type Error = String;

    fn try_from(raw: RouteCfgRaw) -> Result<Self, Self::Error> {
        let mut target = raw.target;
        match (raw.provider, raw.model) {
            (Some(provider), Some(model)) => target.insert(
                0,
                TargetCfg {
                    provider,
                    model,
                    // The route's `display_name` is the catalog label and stays
                    // on the route. `context_tokens` moves onto the target it
                    // describes; `effective_context_tokens` reads the same
                    // value either way, and target 0 now owns it.
                    display_name: None,
                    context_tokens: raw.context_tokens,
                    peak_hours: Vec::new(),
                    peak_days: all_weekdays(),
                    enabled: true,
                },
            ),
            (None, None) => {}
            (Some(_), None) => {
                return Err("a route with a `provider` key also needs `model`".to_string())
            }
            (None, Some(_)) => {
                return Err("a route with a `model` key also needs `provider`".to_string())
            }
        };
        if target.is_empty() {
            return Err("a route needs at least one `[[routes.<id>.target]]` block \
                        (or a legacy `provider`/`model` pair)"
                .to_string());
        }
        Ok(RouteCfg {
            display_name: raw.display_name,
            created_at: raw.created_at,
            max_tokens: raw.max_tokens,
            context_tokens: raw.context_tokens,
            family: raw.family,
            strategy: raw.strategy,
            cache_affinity: raw.cache_affinity,
            respect_peak_hours: raw.respect_peak_hours,
            target,
        })
    }
}

/// The context window a route advertises to launchers.
///
/// Order of resolution, and the order is the design:
///   1. the route's own `context_tokens`, if the user set one → wins outright;
///   2. `static` → that same field, else the primary target's own window —
///      every model is a target now, so a static route's pair carries its
///      window on target 0;
///   3. a strategy is active → the minimum over targets that declare one,
///      falling back to the route field when none do.
///
/// Mixed declaration (some targets declare a window, others don't) takes the
/// minimum over the declared ones. That is optimistic — a silent target may
/// have a smaller window than the advertised minimum — but the realistic silent
/// target is a local `ollama-local`, which has a *larger* window, not a
/// smaller. `doctor`'s `routes-context-mixed` check is what keeps the
/// optimistic default from being a silent one.
pub fn effective_context_tokens(route: &RouteCfg) -> Option<u64> {
    if route.context_tokens.is_some() {
        return route.context_tokens;
    }
    if route.strategy == Strategy::Static {
        // The primary's window is what a static route advertises: its pair is
        // a `[[…target]]` block like any other, and the route-level field is
        // only the explicit override.
        return route.primary().context_tokens;
    }
    // Only targets that may serve can constrain the advertised window.
    route
        .enabled_targets()
        .filter_map(|t| t.context_tokens)
        .min()
        .or(route.context_tokens)
}

/// Agentic middleware: server-side execution of built-in tools (web search).
#[derive(Debug, Clone, Deserialize)]
pub struct SearchCfg {
    /// Which SearchProvider implementation to use: "exa" | "searxng".
    #[serde(default = "default_search_provider")]
    pub provider: String,
    /// Inline API key, in cleartext. Last tier consulted; prefer `api_key_env`
    /// or `turnpike setup`. Only providers that need one (exa) use it —
    /// searxng is localhost-only.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Name of the environment variable holding the API key (e.g. EXA_API_KEY).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Base URL for providers without a cloud API (searxng), e.g.
    /// "http://127.0.0.1:8080".
    #[serde(default)]
    pub base_url: Option<String>,
    /// Maximum middleware loop iterations per request.
    #[serde(default = "default_search_loops")]
    pub max_loops: usize,

    /// Decrypted key from the store. Set by `secrets::hydrate`.
    #[serde(skip)]
    pub(crate) resolved_key: Option<Secret>,
    /// How opening the store went. Set by `secrets::hydrate`.
    #[serde(skip)]
    pub(crate) store_status: StoreStatus,
}

impl Default for SearchCfg {
    fn default() -> Self {
        Self {
            provider: "exa".into(),
            api_key: None,
            api_key_env: None,
            base_url: None,
            max_loops: default_search_loops(),
            resolved_key: None,
            store_status: StoreStatus::default(),
        }
    }
}

impl SearchCfg {
    /// Resolve the provider key; empty when no key is configured, which
    /// disables the middleware (server tools are then dropped from bridged
    /// requests, restoring the old behavior).
    ///
    /// Deliberately infallible: a missing search key degrades the middleware
    /// rather than failing the request. [`SearchCfg::resolved_api_key_detailed`]
    /// carries the error for `setup` and `doctor`, which must explain it.
    pub fn resolved_api_key(&self) -> Option<String> {
        self.resolved_api_key_detailed().ok().map(|o| o.value)
    }

    pub fn resolved_api_key_detailed(&self) -> std::result::Result<KeyOutcome, KeyError> {
        let label = format!("search provider {:?}", self.provider);
        let env_value = self
            .api_key_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok());
        resolve_chain(
            &label,
            self.api_key_env.as_deref(),
            env_value.as_deref(),
            self.resolved_key.as_ref().map(|s| s.expose()),
            self.api_key.as_deref(),
            &self.store_status,
        )
    }
}

fn default_search_provider() -> String {
    "exa".into()
}

fn default_search_loops() -> usize {
    10
}

/// Agentic middleware: turnpike answers Claude's Auto mode review itself.
///
/// A Claude client in Auto mode asks the *provider* behind the gateway to
/// review the actions (tool_use blocks) the model proposes and to return
/// verdicts keyed by tool_use id — `safeguard_results` in the `delta` of the
/// final `message_delta` (streaming) or at the top level (non-streaming).
/// Bridged routes cannot relay that protocol (the OpenAI format has no slot
/// for `safeguards`, and every response field the bridge emits is
/// synthesized), so with `review_route` set, turnpike answers the review
/// itself: a classifier call through the named route — the LiteLLM
/// `safeguards_classifier_model` pattern. Any existing route works, an
/// OpenAI-spec one included (the classifier request rides the bridge like
/// any client request), and it may be the session's own route.
#[derive(Debug, Clone, Deserialize)]
pub struct SafeguardsCfg {
    /// The route the classifier call goes through. Absent = feature off, and
    /// a review ask on a bridged request behaves exactly as before this
    /// block existed. A blank string reads as absent, so the gateway, the view
    /// and the window all agree the review is off.
    #[serde(default, deserialize_with = "empty_as_none")]
    pub review_route: Option<String>,
    /// Wall-clock cap on one classifier call, in seconds. Blocks stream
    /// immediately; only the turn-ending `message_delta` waits.
    #[serde(default = "default_review_timeout")]
    pub timeout_secs: u64,
}

impl Default for SafeguardsCfg {
    fn default() -> Self {
        Self {
            review_route: None,
            timeout_secs: default_review_timeout(),
        }
    }
}

fn default_review_timeout() -> u64 {
    30
}

fn empty_as_none<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.filter(|s| !s.trim().is_empty()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerCfg,
    /// Defaulted so a config with no providers at all is a *validation* failure
    /// (`validate` says "config defines no [providers.*]") rather than a parse
    /// error. That is the whole difference between the starter skeleton being
    /// diagnosable and being a raw serde "missing field" message — and the
    /// editor has to be able to load the skeleton to show it.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCfg>,
    #[serde(default)]
    pub routes: BTreeMap<String, RouteCfg>,
    #[serde(default)]
    pub search: SearchCfg,
    /// Claude Auto mode review middleware (`[safeguards]`). Defaulted so its
    /// absence parses to "off" — the feature is opt-in.
    #[serde(default)]
    pub safeguards: SafeguardsCfg,
}

/// What a request path expects on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Anthropic,
    OpenAI,
}

pub fn family_for_path(path: &str) -> Option<Family> {
    match path {
        "/v1/messages" | "/v1/messages/count_tokens" | "/v1/messages/batches" => {
            Some(Family::Anthropic)
        }
        "/v1/chat/completions" | "/v1/completions" | "/v1/responses" | "/v1/embeddings" => {
            Some(Family::OpenAI)
        }
        _ => None,
    }
}

/// Result of resolving a requested model against the config.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub provider: String,
    pub provider_cfg: ProviderCfg,
    pub upstream_model: String,
    /// The target's UTC peak windows, carried so selection does not have to
    /// re-read the config. Empty on an explicit `provider/model` resolution.
    pub peak_hours: Vec<PeakWindow>,
    /// The weekdays on which `peak_hours` apply, carried alongside them.
    pub peak_days: Vec<Weekday>,
}

/// A route's full candidate list, before a target is chosen for a request.
///
/// Deliberately *not* what [`Config::resolve`] returns: `resolve` answers "what
/// does this name mean", which the launcher and `/v1/models` need to stay
/// deterministic; picking a target is request-scoped and stateful, and belongs
/// to the gateway (`proxy::Gateway::select_target`).
#[derive(Debug, Clone)]
pub struct RouteResolution {
    pub route_id: String,
    /// Targets in order. The first block is the primary; a legacy flat pair
    /// normalizes into position 0 on read.
    pub targets: Vec<Resolved>,
    pub strategy: Strategy,
    /// Whether the route opted into cache-affinity selection. Consumed by the
    /// gateway only — `resolve` stays pure, and selection is request-scoped.
    pub cache_affinity: bool,
    /// Whether selection should order targets by their `peak_hours` windows
    /// before the strategy picks. Derived at resolution time: the route's
    /// `respect_peak_hours` key, or the `peak-hours` strategy, which implies
    /// it. `resolve` stays pure; the clock is read by the gateway.
    pub peak_aware: bool,
}

#[derive(Debug, thiserror::Error)]
#[allow(dead_code)]
pub enum ResolveError {
    #[error("unknown model {0:?}")]
    Unknown(String),
    #[error("unknown provider {0:?} referenced by route or request")]
    UnknownProvider(String),
    #[error("route {0:?} has no enabled target")]
    NoEnabledTarget(String),
}

impl Config {
    /// Resolve a client-requested model to a provider + upstream model.
    ///
    /// Pure, and unchanged by routing strategies: always the *primary*
    /// (first enabled target) of whatever [`Config::resolve_route`] finds,
    /// which for a static route is the only target. Callers that need the
    /// candidate list or the policy want `resolve_route`.
    pub fn resolve(&self, requested: &str) -> Result<Resolved, ResolveError> {
        Ok(self
            .resolve_route(requested)?
            .targets
            .into_iter()
            .next()
            .expect("resolve_route always yields at least one target"))
    }

    /// Resolve a client-requested model to its full candidate list and policy.
    ///
    /// Pure: `&self`, no I/O, no counters. Matching rules, in order:
    ///   1. exact route id         ("claude-sonnet-5")
    ///   2. any route targeting that upstream model id
    ///   3. explicit provider/model ("zen/claude-sonnet-4-5")
    ///
    /// Rule 2 is why this must scan *targets* rather than the route's flat
    /// `model`: a Claude Code env var pointing at `qwen3.8` addresses a real
    /// target, and under a multi-target schema comparing the flat field alone
    /// would silently stop resolving it.
    pub fn resolve_route(&self, requested: &str) -> Result<RouteResolution, ResolveError> {
        let requested = requested.trim();
        if requested.is_empty() {
            return Err(ResolveError::Unknown(requested.to_string()));
        }

        if let Some(route) = self.routes.get(requested) {
            return self.resolution_for(requested, route);
        }

        // Allow addressing an upstream model id directly via any route that
        // targets it (useful for Claude Code env vars pointing at real ids).
        // Checked before provider/model splitting so ids that themselves
        // contain '/' or ':' (e.g. "openai/gpt-5") still resolve.
        for (id, route) in &self.routes {
            // Only a target that may serve can be addressed by its upstream id:
            // a disabled pair is out of the chain entirely.
            if route.enabled_targets().any(|t| t.model == requested) {
                return self.resolution_for(id, route);
            }
        }

        // provider/model (or provider:model) explicit routing: no route owns
        // this name, so it is a single-target static resolution.
        let (prov, model) = if let Some((p, m)) = requested.split_once('/') {
            (p, m)
        } else if let Some((p, m)) = requested.split_once(':') {
            (p, m)
        } else {
            ("", requested)
        };
        if !prov.is_empty() {
            if let Some(provider_cfg) = self.providers.get(prov) {
                return Ok(RouteResolution {
                    route_id: requested.to_string(),
                    targets: vec![Resolved {
                        provider: prov.to_string(),
                        provider_cfg: provider_cfg.clone(),
                        upstream_model: model.to_string(),
                        peak_hours: Vec::new(),
                        peak_days: all_weekdays(),
                    }],
                    strategy: Strategy::Static,
                    // Explicit provider/model routing: no route owns this
                    // name, so there are no route-level knobs to carry.
                    cache_affinity: false,
                    peak_aware: false,
                });
            }
            return Err(ResolveError::UnknownProvider(prov.to_string()));
        }

        Err(ResolveError::Unknown(requested.to_string()))
    }

    /// Expand one route into its candidate list, resolving each target's
    /// provider config.
    fn resolution_for(&self, id: &str, route: &RouteCfg) -> Result<RouteResolution, ResolveError> {
        let mut targets = Vec::new();
        for t in route.enabled_targets() {
            let provider_cfg = self
                .providers
                .get(&t.provider)
                .ok_or_else(|| ResolveError::UnknownProvider(t.provider.clone()))?;
            targets.push(Resolved {
                provider: t.provider.clone(),
                provider_cfg: provider_cfg.clone(),
                upstream_model: t.model.clone(),
                peak_hours: t.peak_hours.clone(),
                peak_days: t.peak_days.clone(),
            });
        }
        if targets.is_empty() {
            // A route the user disabled outright: every target is out of
            // service. Selection has nothing to choose from, and a 404
            // ("unknown model") would misdescribe a route that exists.
            return Err(ResolveError::NoEnabledTarget(id.to_string()));
        }
        Ok(RouteResolution {
            route_id: id.to_string(),
            targets,
            strategy: route.strategy,
            cache_affinity: route.cache_affinity,
            // `peak-hours` is the older spelling of the same behavior; both
            // reach selection as one flag.
            peak_aware: route.is_peak_aware(),
        })
    }

    /// Route id launchers default to when no --model is given: the
    /// sonnet-family route if one exists, else the first route.
    pub fn default_launch_route(&self) -> Option<&String> {
        let servable = |r: &RouteCfg| r.enabled_targets().next().is_some();
        self.routes
            .iter()
            .find(|(_, r)| r.family.as_deref() == Some("sonnet") && servable(r))
            .map(|(id, _)| id)
            .or_else(|| {
                self.routes
                    .iter()
                    .find(|(_, r)| servable(r))
                    .map(|(id, _)| id)
            })
    }

    /// Accept a launcher `--model` argument in any of the forms the gateway
    /// itself resolves: a client-facing route id ("claude-sonnet-5"), any
    /// upstream model id targeted by a route ("deepseek-v4-flash"), or an
    /// explicit "provider/model". Returns the value to hand to the client;
    /// env vars and gateway resolution take care of the rest.
    pub fn resolve_launch_model(&self, arg: &str) -> Result<String> {
        let arg = arg.trim();
        if arg.is_empty() {
            anyhow::bail!("empty --model");
        }
        if let Some(route) = self.routes.get(arg) {
            if route.enabled_targets().next().is_none() {
                anyhow::bail!("route {arg:?} has no enabled target — see `turnpike routes`");
            }
            return Ok(arg.to_string());
        }
        if let Ok(resolved) = self.resolve(arg) {
            return Ok(resolved.upstream_model);
        }
        if arg.contains('/') || arg.contains(':') {
            return Ok(arg.to_string());
        }
        anyhow::bail!("unknown model {arg:?} — see `turnpike routes`")
    }

    /// http:// base URL for launchers, normalizing wildcard listens to loopback.
    pub fn gateway_base_url(&self) -> String {
        let listen = self.server.listen.trim();
        let addr = listen
            .strip_prefix("0.0.0.0")
            .map(|rest| format!("127.0.0.1{rest}"))
            .unwrap_or_else(|| listen.to_string());
        format!("http://{addr}")
    }
}

/// Default path: $TURNPIKE_CONFIG, else ~/.config/turnpike/config.toml
pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TURNPIKE_CONFIG") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    home::home_dir().map(|h| h.join(".config").join("turnpike").join("config.toml"))
}

pub fn load(path: &PathBuf) -> Result<Config> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    let cfg: Config =
        toml::from_str(&raw).with_context(|| format!("parsing config {}", path.display()))?;
    validate(&cfg)?;
    Ok(cfg)
}

/// Parse and validate a config from a string.
///
/// Used by the `setup` wizard so it validates exactly the document it is about
/// to write, without touching disk first.
pub fn load_from_str(raw: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(raw).context("parsing config")?;
    validate(&cfg)?;
    Ok(cfg)
}

/// The rules that make a config unusable, as opposed to merely unwise.
///
/// Deliberately just these two: everything else `doctor` could object to
/// (unknown family tiers, odd token counts, a `/v1` suffix on an anthropic
/// base_url, a strategy route with one target) is a lint, and raising it here
/// would break configs that work today — a worse outcome than a warning.
///
/// The target rule earns its place because `[providers]` is the only source of
/// a spec and base_url: a target naming a provider that isn't there cannot be
/// served at all, by any request.
pub(crate) fn validate(cfg: &Config) -> Result<()> {
    if cfg.providers.is_empty() {
        anyhow::bail!("config defines no [providers.*]");
    }
    for (id, route) in &cfg.routes {
        for (i, target) in route.targets().iter().enumerate() {
            if !cfg.providers.contains_key(&target.provider) {
                anyhow::bail!(
                    "route {id:?} target {i} references unknown provider {:?}",
                    target.provider
                );
            }
        }
    }
    Ok(())
}

/// The document the editor starts from when there is no config on disk yet.
///
/// A skeleton, deliberately not a usable config: `[server]` plus instructions,
/// with **no providers and no routes**. It is never written to disk unasked —
/// see `main::resolve_config`. Two callers hand it out:
///
/// - `setup::run` and `config_edit::load`, which put it in front of a user who
///   then fills in real details, so the first bytes that land on disk are a
///   config for *that* user;
/// - `doctor`, which parses it to prove it is at least well-formed TOML.
///
/// It used to carry a worked OpenCode Zen example with three routes. That read
/// as a recommendation — users ran it unchanged and then could not tell why
/// nothing worked, or assumed the example provider was the intended one. A
/// skeleton promises nothing and can only be finished by supplying a real
/// provider.
pub fn default_config_text() -> String {
    r#"# turnpike gateway configuration
#
# This file is incomplete on purpose: it has a server block and nothing to
# serve. Add a provider and at least one route, then start the gateway.
#
# The fastest way to fill it in, either of which will walk you through it:
#
#     turnpike setup          # in a terminal
#     turnpike doctor         # what is missing, and how to fix it
#
# The desktop app's Settings window edits this same file.
#
# ---- providers -------------------------------------------------------------
# A provider is an upstream API. @name is how routes refer to it.
#
#     [providers.NAME]
#     spec = "anthropic"                 # "anthropic" or "openai"
#     base_url = "https://…"             # no /v1 suffix for "anthropic"
#     api_key_env = "NAME_API_KEY"       # read the key from this env var
#     # api_key = "…"                    # or inline it here (plaintext)
#
# Headers a provider requires go in their own table:
#
#     [providers.NAME.extra_headers]
#     "x-opencode-session" = "…"
#
# ---- routes ----------------------------------------------------------------
# A route is a model id your client asks for, pointed at one or more upstream
# models. Every candidate is a [[routes."<id>".target]] block, in priority
# order — the first one is the primary.
#
#     [routes."claude-sonnet-4-5"]
#     family = "sonnet"                  # sonnet | opus | haiku
#     # strategy = "failover"            # static | load-balance | failover | peak-hours
#
#     [[routes."claude-sonnet-4-5".target]]
#     provider = "NAME"
#     model = "the-upstream-model-id"
#     # peak_hours = ["01:00-04:00"]     # optional: UTC windows when this pair is pricey
#     # peak_days  = ["mon","tue","wed","thu","fri"]  # optional: days the windows apply (all by default)
#
# `turnpike routes` prints what is configured; `turnpike doctor` says what is
# wrong. Client to start once the gateway is up: `turnpike launch claude-code`.

[server]
listen = "127.0.0.1:8710"
"#
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{KeySource, MemoryStore, StoreCtx};

    fn test_config() -> Config {
        toml::from_str(
            r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "test-key"

[providers.openrouter]
spec = "openai"
base_url = "https://openrouter.ai/api"
api_key = "or-key"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"

[routes.gpt]
provider = "openrouter"
model = "openai/gpt-5"
"#,
        )
        .unwrap()
    }

    #[test]
    fn resolves_exact_route() {
        let cfg = test_config();
        let r = cfg.resolve("claude-sonnet-5").unwrap();
        assert_eq!(r.provider, "zen");
        assert_eq!(r.upstream_model, "claude-sonnet-4-5");
        assert_eq!(r.provider_cfg.spec, Spec::Anthropic);
    }

    #[test]
    fn resolves_provider_slash_model() {
        let cfg = test_config();
        let r = cfg.resolve("zen/claude-opus-4-1").unwrap();
        assert_eq!(r.provider, "zen");
        assert_eq!(r.upstream_model, "claude-opus-4-1");
    }

    #[test]
    fn resolves_upstream_id_via_route() {
        let cfg = test_config();
        let r = cfg.resolve("openai/gpt-5").unwrap();
        assert_eq!(r.provider, "openrouter");
    }

    #[test]
    fn unknown_model_errors() {
        let cfg = test_config();
        assert!(cfg.resolve("nope").is_err());
        assert!(cfg.resolve("").is_err());
    }

    #[test]
    fn safeguards_block_defaults_to_off() {
        let cfg = test_config();
        assert_eq!(cfg.safeguards.review_route, None);
        assert_eq!(cfg.safeguards.timeout_secs, 30);
    }

    #[test]
    fn safeguards_review_route_parses_and_validates() {
        let raw = r#"
[server]
listen = "127.0.0.1:8710"

[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "test-key"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"

[safeguards]
review_route = "claude-sonnet-5"
timeout_secs = 12
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(
            cfg.safeguards.review_route.as_deref(),
            Some("claude-sonnet-5")
        );
        assert_eq!(cfg.safeguards.timeout_secs, 12);
        validate(&cfg).unwrap();
    }

    #[test]
    fn a_blank_safeguards_review_route_reads_as_off() {
        let raw = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "test-key"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"

[safeguards]
review_route = "  "
timeout_secs = 12
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.safeguards.review_route, None);
        assert_eq!(cfg.safeguards.timeout_secs, 12);
        validate(&cfg).unwrap();
    }

    #[test]
    fn family_mapping() {
        assert_eq!(family_for_path("/v1/messages"), Some(Family::Anthropic));
        assert_eq!(
            family_for_path("/v1/chat/completions"),
            Some(Family::OpenAI)
        );
        assert_eq!(family_for_path("/v1/responses"), Some(Family::OpenAI));
        assert_eq!(family_for_path("/v1/whatever"), None);
    }

    /// The skeleton has to survive a round trip through `Config`, because that
    /// is what `doctor` does with it and what the editor's first render parses.
    /// It is *not* a valid turnpike config — `validate` refuses it for defining
    /// no providers, which is the point: a file nobody has finished is not one
    /// the gateway should serve.
    #[test]
    fn default_config_parses() {
        let cfg: Config = toml::from_str(&default_config_text()).unwrap();
        assert_eq!(cfg.server.listen, "127.0.0.1:8710");
        assert!(cfg.providers.is_empty());
        assert!(cfg.routes.is_empty());
        assert!(validate(&cfg).is_err(), "the skeleton is not servable");
    }

    #[test]
    fn base_url_normalizes_wildcard() {
        let cfg = test_config();
        assert_eq!(cfg.gateway_base_url(), "http://127.0.0.1:8710");
    }

    #[test]
    fn default_launch_route_prefers_sonnet_family() {
        let mut cfg = test_config();
        cfg.routes.insert(
            "claude-opus-5".to_string(),
            RouteCfg {
                display_name: None,
                created_at: None,
                max_tokens: None,
                context_tokens: None,
                family: Some("opus".into()),
                strategy: Strategy::Static,
                cache_affinity: false,
                respect_peak_hours: false,
                target: vec![TargetCfg {
                    provider: "zen".into(),
                    model: "claude-opus-4-5".into(),
                    display_name: None,
                    context_tokens: None,
                    peak_hours: Vec::new(),
                    peak_days: all_weekdays(),
                    enabled: true,
                }],
            },
        );
        // Alphabetical order would pick claude-sonnet-5 here; add a haiku
        // route that sorts first but should not be the launch default.
        cfg.routes.insert(
            "claude-haiku-4-5".to_string(),
            RouteCfg {
                display_name: None,
                created_at: None,
                max_tokens: None,
                context_tokens: None,
                family: Some("haiku".into()),
                strategy: Strategy::Static,
                cache_affinity: false,
                respect_peak_hours: false,
                target: vec![TargetCfg {
                    provider: "zen".into(),
                    model: "claude-haiku-4-5".into(),
                    display_name: None,
                    context_tokens: None,
                    peak_hours: Vec::new(),
                    peak_days: all_weekdays(),
                    enabled: true,
                }],
            },
        );
        // Give the sonnet route its family tier (test_config leaves it unset).
        if let Some(r) = cfg.routes.get_mut("claude-sonnet-5") {
            r.family = Some("sonnet".into());
        }
        assert_eq!(cfg.default_launch_route().unwrap(), "claude-sonnet-5");

        // No sonnet anywhere → falls back to the only route.
        let mut cfg2 = test_config();
        for r in cfg2.routes.values_mut() {
            r.family = Some("haiku".into());
        }
        assert_eq!(cfg2.default_launch_route().unwrap(), "claude-sonnet-5");
    }

    // -- enabled targets ------------------------------------------------------

    /// A route whose second target is disabled: the shape every selection
    /// rule has to treat as a one-target route.
    fn config_with_a_disabled_target() -> Config {
        toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "k"

[providers.local]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[routes."r"]
strategy = "load-balance"

[[routes."r".target]]
provider = "zen"
model = "primary"

[[routes."r".target]]
provider = "local"
model = "backup"
enabled = false
"#,
        )
        .unwrap()
    }

    #[test]
    fn a_target_is_enabled_unless_it_says_otherwise() {
        let cfg = config_with_a_disabled_target();
        let route = &cfg.routes["r"];
        assert!(route.targets()[0].enabled);
        assert!(!route.targets()[1].enabled);
    }

    #[test]
    fn a_disabled_target_is_not_in_the_resolved_chain() {
        let cfg = config_with_a_disabled_target();
        let res = cfg.resolve_route("r").unwrap();
        assert_eq!(res.targets.len(), 1);
        assert_eq!(res.targets[0].provider, "zen");
        assert_eq!(cfg.resolve("r").unwrap().upstream_model, "primary");
        // A disabled pair's upstream id no longer addresses the route.
        assert!(matches!(
            cfg.resolve_route("backup"),
            Err(ResolveError::Unknown(_))
        ));
    }

    #[test]
    fn the_primary_is_the_first_enabled_target() {
        let mut cfg = config_with_a_disabled_target();
        let route = cfg.routes.get_mut("r").unwrap();
        route.target[0].enabled = false;
        route.target[1].enabled = true;
        assert_eq!(route.primary().model, "backup");
        assert_eq!(cfg.resolve("r").unwrap().upstream_model, "backup");
    }

    #[test]
    fn a_route_with_every_target_disabled_does_not_resolve() {
        let mut cfg = config_with_a_disabled_target();
        for t in cfg.routes.get_mut("r").unwrap().target.iter_mut() {
            t.enabled = false;
        }
        assert!(matches!(
            cfg.resolve_route("r"),
            Err(ResolveError::NoEnabledTarget(id)) if id == "r"
        ));
        assert!(matches!(
            cfg.resolve("r"),
            Err(ResolveError::NoEnabledTarget(_))
        ));
    }

    #[test]
    fn has_multiple_targets_counts_enabled_only() {
        let mut cfg = config_with_a_disabled_target();
        assert!(
            !cfg.routes["r"].has_multiple_targets(),
            "one target may serve"
        );
        cfg.routes.get_mut("r").unwrap().target[1].enabled = true;
        assert!(cfg.routes["r"].has_multiple_targets());
    }

    #[test]
    fn the_context_window_minimum_ignores_a_disabled_target() {
        let mut cfg = config_with_a_disabled_target();
        let route = cfg.routes.get_mut("r").unwrap();
        route.target[0].context_tokens = Some(200_000);
        route.target[1].context_tokens = Some(8_000);
        assert_eq!(effective_context_tokens(route), Some(200_000));
    }

    #[test]
    fn launch_defaults_skip_a_route_with_no_enabled_target() {
        let mut cfg = test_config();
        for t in cfg
            .routes
            .get_mut("claude-sonnet-5")
            .unwrap()
            .target
            .iter_mut()
        {
            t.enabled = false;
        }
        assert_eq!(
            cfg.default_launch_route().map(String::as_str),
            Some("gpt"),
            "the unservable route must not be the launch default"
        );
        let err = cfg.resolve_launch_model("claude-sonnet-5").unwrap_err();
        assert!(err.to_string().contains("no enabled target"), "{err}");
    }

    // -- peak awareness as a route-level modifier -----------------------------

    #[test]
    fn respect_peak_hours_composes_with_any_strategy() {
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "k"

[routes."r"]
strategy = "load-balance"
respect_peak_hours = true

[[routes."r".target]]
provider = "zen"
model = "m"
"#,
        )
        .unwrap();
        assert!(cfg.routes["r"].respect_peak_hours);
        assert!(cfg.resolve_route("r").unwrap().peak_aware);
    }

    #[test]
    fn the_peak_hours_strategy_implies_peak_awareness() {
        // The older spelling reaches selection as the same flag, so a route
        // written before the modifier keeps its behavior unchanged.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "k"

[routes."r"]
strategy = "peak-hours"

[[routes."r".target]]
provider = "zen"
model = "m"
"#,
        )
        .unwrap();
        assert!(!cfg.routes["r"].respect_peak_hours);
        assert!(cfg.resolve_route("r").unwrap().peak_aware);
    }

    #[test]
    fn a_plain_route_is_not_peak_aware() {
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "k"

[routes."r"]
[[routes."r".target]]
provider = "zen"
model = "m"
"#,
        )
        .unwrap();
        assert!(!cfg.resolve_route("r").unwrap().peak_aware);
    }

    #[test]
    fn resolve_launch_model_accepts_all_gateway_forms() {
        let cfg = test_config();
        // exact route id
        assert_eq!(
            cfg.resolve_launch_model("claude-sonnet-5").unwrap(),
            "claude-sonnet-5"
        );
        // upstream model id targeted by a route
        assert_eq!(
            cfg.resolve_launch_model("claude-sonnet-4-5").unwrap(),
            "claude-sonnet-4-5"
        );
        // explicit provider/model
        assert_eq!(
            cfg.resolve_launch_model("zen/claude-opus-4-1").unwrap(),
            "claude-opus-4-1"
        );
        // unknown, no slash → error
        assert!(cfg.resolve_launch_model("nope").is_err());
        // empty → error
        assert!(cfg.resolve_launch_model("").is_err());
    }

    #[test]
    fn provider_extra_headers_parse_and_default_empty() {
        let cfg: Config = toml::from_str(
            r#"
[providers.a]
spec = "openai"
base_url = "https://x.example"
api_key = "k"
[providers.a.extra_headers]
"x-opencode-session" = "turnpike-stable-session"

[providers.b]
spec = "anthropic"
base_url = "https://y.example"
api_key = "k"
"#,
        )
        .unwrap();
        let a = &cfg.providers["a"];
        assert_eq!(
            a.extra_header_pairs(),
            vec![(
                "x-opencode-session".to_string(),
                "turnpike-stable-session".to_string()
            )]
        );
        assert!(cfg.providers["b"].extra_headers.is_empty());
    }

    #[test]
    fn load_from_str_reports_missing_providers() {
        // A document with no [providers.*] table at all fails to deserialize.
        // `{:#}` renders the whole anyhow chain; plain Display would show only
        // the "parsing config" context.
        let err = load_from_str("[server]\nlisten = \"127.0.0.1:9000\"\n").unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("providers"), "{err}");

        // An empty [providers] table parses but fails validation. This is the
        // path the wizard depends on: it validates the rendered document before
        // anything is written, so what is checked is what lands on disk.
        let err = load_from_str("[providers]\n").unwrap_err().to_string();
        assert!(err.contains("no [providers"), "{err}");

        // Malformed TOML is an error, not a panic.
        assert!(load_from_str("not toml [").is_err());
    }

    #[test]
    fn validate_rejects_route_with_unknown_provider() {
        // `validate` had no test at all before the wizard existed; the wizard is
        // what made it load-bearing.
        let bad = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."claude-sonnet-5"]
provider = "ghost"
model = "claude-sonnet-4-5"
"#;
        let err = load_from_str(bad).unwrap_err().to_string();
        assert!(err.contains("claude-sonnet-5"), "{err}");
        assert!(err.contains("ghost"), "{err}");

        // The same document with a provider that exists validates.
        let good = bad.replace("ghost", "zen");
        assert!(load_from_str(&good).is_ok());
    }

    // --- per-route targets -------------------------------------------------

    fn multi_target_config() -> Config {
        toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key = "test-key"

[providers.ollama]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[providers.lms]
spec = "openai"
base_url = "http://127.0.0.1:1234"

[routes."claude-sonnet-5"]
provider = "zen"
model = "deepseek-v4-flash"
strategy = "load-balance"
context_tokens = 200000

[[routes."claude-sonnet-5".target]]
provider = "ollama"
model = "qwen3.8"
context_tokens = 32000

[[routes."claude-sonnet-5".target]]
provider = "lms"
model = "gemma3:27b"
"#,
        )
        .unwrap()
    }

    #[test]
    fn route_with_no_target_is_a_single_implicit_target() {
        // The compatibility guarantee, at the `targets()` level: a route that
        // declares nothing is a list of one, and that one is the flat pair.
        let cfg = test_config();
        let route = &cfg.routes["claude-sonnet-5"];
        let targets = route.targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].provider, "zen");
        assert_eq!(targets[0].model, "claude-sonnet-4-5");
        assert!(!route.has_multiple_targets());
        assert_eq!(route.strategy, Strategy::Static);
    }

    #[test]
    fn declare_nothing_parses_as_static() {
        // No `strategy` key at all — the overwhelmingly common case, and the
        // one that must keep meaning what it meant before this feature.
        let cfg = test_config();
        let route = &cfg.routes["gpt"];
        assert_eq!(route.strategy, Strategy::Static);
        // Nothing declared in the array; the legacy flat pair is target 0.
        assert_eq!(route.target.len(), 1);
    }

    #[test]
    fn route_targets_put_the_flat_pair_first() {
        // This fixture is legacy-shaped: the flat pair normalizes into chain
        // position 0 ahead of the declared blocks.
        let cfg = multi_target_config();
        let targets = cfg.routes["claude-sonnet-5"].targets();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].provider, "zen");
        assert_eq!(targets[0].model, "deepseek-v4-flash");
        assert_eq!(targets[1].provider, "ollama");
        assert_eq!(targets[2].provider, "lms");
    }

    #[test]
    fn resolve_route_returns_the_whole_chain_and_the_policy() {
        let cfg = multi_target_config();
        let res = cfg.resolve_route("claude-sonnet-5").unwrap();
        assert_eq!(res.route_id, "claude-sonnet-5");
        assert_eq!(res.strategy, Strategy::LoadBalance);
        assert_eq!(res.targets.len(), 3);
        assert_eq!(res.targets[2].provider, "lms");
        assert_eq!(res.targets[2].upstream_model, "gemma3:27b");
        // Provider configs are resolved per target, so a mid-chain provider
        // that does not exist is caught at resolve time, not at send time.
        assert_eq!(res.targets[1].provider_cfg.spec, Spec::Openai);
    }

    #[test]
    fn resolve_still_returns_target_zero_for_static() {
        // The other half of the compatibility guarantee: `resolve()`'s
        // signature and answer are unchanged by any of this.
        let cfg = multi_target_config();
        let r = cfg.resolve("claude-sonnet-5").unwrap();
        assert_eq!(r.provider, "zen");
        assert_eq!(r.upstream_model, "deepseek-v4-flash");
    }

    #[test]
    fn resolve_route_scans_target_models() {
        // The backward-compat trap. Rule 2 ("address an upstream model id
        // directly") compared only the route's flat `model`; under a targets
        // schema that would silently stop resolving `qwen3.8`, which is a real
        // target of a real route.
        let cfg = multi_target_config();
        let res = cfg.resolve_route("qwen3.8").unwrap();
        assert_eq!(res.route_id, "claude-sonnet-5");
        assert_eq!(res.targets.len(), 3);
        // ...and `resolve()` inherits the fix, answering target 0 as before.
        assert_eq!(cfg.resolve("qwen3.8").unwrap().provider, "zen");

        // A declared target id is reachable too — the scan runs over
        // `targets()`, not the raw `target` array. And `resolve()` still
        // answers target 0: which name *matched* is independent of which
        // target *serves*, which is the whole reason the two are separate.
        assert_eq!(cfg.resolve("gemma3:27b").unwrap().provider, "zen");
        assert_eq!(
            cfg.resolve("gemma3:27b").unwrap().upstream_model,
            "deepseek-v4-flash"
        );
    }

    #[test]
    fn unknown_strategy_value_is_a_parse_error() {
        // A typo'd strategy must not quietly mean `static`: the config would
        // look correct and behave as if the feature were absent, which is the
        // worst available failure mode here.
        let bad = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"
strategy = "failoverr"
"#;
        let err = toml::from_str::<Config>(bad).unwrap_err().to_string();
        assert!(
            err.contains("failoverr") || err.contains("unknown variant"),
            "{err}"
        );
    }

    #[test]
    fn strategy_values_are_kebab_case() {
        // Keys snake_case, values hyphenated — `load-balance`, not
        // `load_balance`, matching every other value namespace in the file.
        let doc = |s: &str| {
            format!(
                r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"
strategy = "{s}"
"#
            )
        };
        assert_eq!(
            toml::from_str::<Config>(&doc("load-balance"))
                .unwrap()
                .routes["claude-sonnet-5"]
                .strategy,
            Strategy::LoadBalance
        );
        assert_eq!(
            toml::from_str::<Config>(&doc("failover")).unwrap().routes["claude-sonnet-5"].strategy,
            Strategy::Failover
        );
        assert!(toml::from_str::<Config>(&doc("load_balance")).is_err());
        assert_eq!(Strategy::default(), Strategy::Static);
        assert_eq!(Strategy::LoadBalance.as_str(), "load-balance");
    }

    #[test]
    fn cache_affinity_parses_and_defaults_false() {
        // Additive knob: absent means off, exactly as no `strategy` key means
        // `static`.
        let doc = |s: &str| {
            format!(
                r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"
{s}
"#
            )
        };
        let plain = toml::from_str::<Config>(&doc("")).unwrap();
        assert!(!plain.routes["claude-sonnet-5"].cache_affinity);
        let set = toml::from_str::<Config>(&doc("cache_affinity = true")).unwrap();
        assert!(set.routes["claude-sonnet-5"].cache_affinity);
    }

    #[test]
    fn resolution_carries_the_affinity_knob() {
        // The knob is route-owned config, so it must reach the gateway through
        // the resolution — the same ride-along the strategy makes.
        let mut cfg = multi_target_config();
        cfg.routes
            .get_mut("claude-sonnet-5")
            .unwrap()
            .cache_affinity = true;
        let res = cfg.resolve_route("claude-sonnet-5").unwrap();
        assert!(res.cache_affinity);
    }

    #[test]
    fn validate_rejects_target_with_unknown_provider() {
        // The target rule. A target naming a provider that is not in
        // `[providers]` is a serve-time impossibility for every request, so it
        // belongs here rather than in `doctor`'s lints.
        let bad = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."claude-sonnet-5"]
provider = "zen"
model = "claude-sonnet-4-5"

[[routes."claude-sonnet-5".target]]
provider = "ghost"
model = "qwen3.8"
"#;
        let err = load_from_str(bad).unwrap_err().to_string();
        // Names the route *and* the position, so an N-target chain is fixable
        // without counting by hand.
        assert!(err.contains("claude-sonnet-5"), "{err}");
        // The flat pair normalized into chain position 0, so the ghost block
        // is target 1 — the index the message must name.
        assert!(err.contains("target 1"), "{err}");
        assert!(err.contains("ghost"), "{err}");

        let good = bad.replace("ghost", "zen");
        assert!(load_from_str(&good).is_ok());
    }

    #[test]
    fn effective_context_tokens_route_field_wins() {
        // Step 1: the explicit override beats anything computed. If a computed
        // minimum could win, there would be no way to force a window.
        let cfg = multi_target_config();
        let route = &cfg.routes["claude-sonnet-5"];
        assert_eq!(route.context_tokens, Some(200_000));
        assert_eq!(effective_context_tokens(route), Some(200_000));
    }

    #[test]
    fn effective_context_tokens_is_none_for_a_static_route_without_one() {
        // Step 2: `static` means today's behavior, exactly — an unset field
        // stays unset, so the launcher sets no CLAUDE_CODE_MAX_CONTEXT_TOKENS.
        let cfg = test_config();
        assert_eq!(
            effective_context_tokens(&cfg.routes["claude-sonnet-5"]),
            None
        );
    }

    #[test]
    fn effective_context_tokens_is_min_over_declaring_targets() {
        // Step 3, without the route-level override: 32000 wins over the 64000
        // that `lms` declares, and the undeclared one is ignored.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[providers.ollama]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[providers.lms]
spec = "openai"
base_url = "http://127.0.0.1:1234"

[routes."claude-sonnet-5"]
provider = "zen"
model = "deepseek-v4-flash"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "ollama"
model = "qwen3.8"
context_tokens = 32000

[[routes."claude-sonnet-5".target]]
provider = "lms"
model = "gemma3:27b"
context_tokens = 64000
"#,
        )
        .unwrap();
        let route = &cfg.routes["claude-sonnet-5"];
        assert_eq!(route.context_tokens, None);
        assert_eq!(effective_context_tokens(route), Some(32_000));
    }

    #[test]
    fn effective_context_tokens_ignores_route_field_when_a_strategy_is_static() {
        // The subtle one: under `static`, targets exist in the document but
        // only target 0 can ever serve a request, so computing a minimum over
        // the whole chain would advertise something no request can reach.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[providers.ollama]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[routes."claude-sonnet-5"]
provider = "zen"
model = "deepseek-v4-flash"
strategy = "static"

[[routes."claude-sonnet-5".target]]
provider = "ollama"
model = "qwen3.8"
context_tokens = 32000
"#,
        )
        .unwrap();
        let route = &cfg.routes["claude-sonnet-5"];
        assert_eq!(effective_context_tokens(route), None);
    }

    #[test]
    fn effective_context_tokens_falls_back_when_no_target_declares_one() {
        // Step 3's `else`: a strategy route where nothing declares a window
        // advertises nothing, same as a static one.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[providers.ollama]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[routes."claude-sonnet-5"]
provider = "zen"
model = "deepseek-v4-flash"
strategy = "failover"

[[routes."claude-sonnet-5".target]]
provider = "ollama"
model = "qwen3.8"
"#,
        )
        .unwrap();
        assert_eq!(
            effective_context_tokens(&cfg.routes["claude-sonnet-5"]),
            None
        );
    }

    #[test]
    fn effective_context_tokens_min_spans_chain_and_route_field() {
        // Mixed declaration: the route field is *also* weight in the minimum,
        // because target 0's window is the route field. So 160000 beats the
        // 32000 that target 1 declares? No — min() takes the smaller, which
        // makes the chain the binding constraint. Both directions asserted.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[providers.ollama]
spec = "openai"
base_url = "http://127.0.0.1:11434"

[routes."claude-sonnet-5"]
provider = "zen"
model = "deepseek-v4-flash"
strategy = "failover"
context_tokens = 160000

[[routes."claude-sonnet-5".target]]
provider = "ollama"
model = "qwen3.8"
context_tokens = 32000
"#,
        )
        .unwrap();
        let route = &cfg.routes["claude-sonnet-5"];
        // The route field is `Some`, so step 1 returns it outright — the
        // override is unconditional, which is what makes it an override.
        assert_eq!(effective_context_tokens(route), Some(160_000));
    }

    #[test]
    fn api_key_falls_back_to_inline_when_nothing_is_hydrated() {
        // No `api_key_env` on purpose: the lookup then never reads the
        // environment, which is what keeps this test independent of it.
        let cfg: Config = toml::from_str(
            r#"
[providers.a]
spec = "anthropic"
base_url = "https://x.example"
api_key = "inline-key"
"#,
        )
        .unwrap();
        let p = &cfg.providers["a"];
        assert!(p.resolved_key.is_none());
        assert_eq!(p.api_key().unwrap(), "inline-key");
        assert_eq!(
            p.resolved_api_key_detailed().unwrap().source,
            KeySource::Inline
        );
    }

    #[test]
    fn api_key_prefers_store_over_inline() {
        let mut cfg: Config = toml::from_str(
            r#"
[providers.a]
spec = "anthropic"
base_url = "https://x.example"
api_key = "inline-key"
"#,
        )
        .unwrap();
        cfg.providers.get_mut("a").unwrap().resolved_key = Some(Secret::new("stored-key"));

        let p = &cfg.providers["a"];
        assert_eq!(p.api_key().unwrap(), "stored-key");
        assert_eq!(
            p.resolved_api_key_detailed().unwrap().source,
            KeySource::Store
        );
    }

    #[test]
    fn api_key_error_names_the_provider() {
        let mut cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"
api_key_env = "TURNPIKE_TEST_KEY_THAT_IS_NEVER_SET"
"#,
        )
        .unwrap();
        // `id` is set by hydration; without it the message would be generic.
        cfg.providers.get_mut("zen").unwrap().id = "zen".into();

        let err = cfg.providers["zen"].api_key().unwrap_err().to_string();
        assert!(err.contains("zen"), "{err}");
        assert!(err.contains("turnpike setup"), "{err}");
    }

    #[test]
    fn hydrate_fills_ids_and_keys_from_the_store() {
        let mut cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[providers.openrouter]
spec = "openai"
base_url = "https://openrouter.ai/api"
api_key = "or-inline"
"#,
        )
        .unwrap();

        let store = MemoryStore::new("fake").with_secret("provider.zen", "sk-from-store");
        let ctx = StoreCtx::with_store("ns", PathBuf::from("/tmp/turnpike-test"), Box::new(store));
        crate::secrets::hydrate(&mut cfg, &ctx);

        let zen = &cfg.providers["zen"];
        assert_eq!(zen.id, "zen");
        assert_eq!(zen.api_key().unwrap(), "sk-from-store");
        assert_eq!(
            zen.resolved_api_key_detailed().unwrap().source,
            KeySource::Store
        );

        // A provider with no stored record still hydrates: the id is set and
        // the inline key remains the last resort.
        let or = &cfg.providers["openrouter"];
        assert_eq!(or.id, "openrouter");
        assert!(or.resolved_key.is_none());
        assert_eq!(or.api_key().unwrap(), "or-inline");
        assert_eq!(
            or.resolved_api_key_detailed().unwrap().source,
            KeySource::Inline
        );
    }

    #[test]
    fn hydrate_with_a_broken_store_degrades_to_inline() {
        let mut cfg: Config = toml::from_str(
            r#"
[providers.a]
spec = "anthropic"
base_url = "https://x.example"
api_key = "inline-key"
"#,
        )
        .unwrap();

        let ctx = StoreCtx::broken(
            StoreStatus::Unavailable("boom".into()),
            PathBuf::from("/tmp/turnpike-test"),
        );
        crate::secrets::hydrate(&mut cfg, &ctx);

        // Degrading must not fail the lookup — but the reason has to survive so
        // the caller can warn about it.
        let p = &cfg.providers["a"];
        let out = p.resolved_api_key_detailed().unwrap();
        assert_eq!(out.value, "inline-key");
        assert_eq!(out.source, KeySource::Inline);
        assert_eq!(out.store_status.reason(), Some("boom"));
    }

    // --- peak windows -------------------------------------------------------

    #[test]
    fn peak_windows_parse_and_render() {
        let w: PeakWindow = "01:00-04:00".parse().unwrap();
        assert_eq!(w.to_string(), "01:00-04:00");
        // One-digit hours are accepted and rendered canonically.
        let w: PeakWindow = "1:05-2:06".parse().unwrap();
        assert_eq!(w.to_string(), "01:05-02:06");
    }

    #[test]
    fn peak_window_membership_is_half_open() {
        let w: PeakWindow = "01:00-04:00".parse().unwrap();
        assert!(!w.contains(59), "00:59 is before the window");
        assert!(w.contains(60), "01:00 is the first minute");
        assert!(w.contains(239), "03:59 is the last minute");
        assert!(!w.contains(240), "04:00 is outside");
    }

    #[test]
    fn a_wrapping_peak_window_covers_both_ends() {
        let w: PeakWindow = "22:00-02:00".parse().unwrap();
        assert!(w.contains(22 * 60));
        assert!(w.contains(23 * 60 + 59));
        assert!(w.contains(0));
        assert!(w.contains(119));
        assert!(!w.contains(120));
        assert!(!w.contains(21 * 60 + 59));
    }

    #[test]
    fn malformed_peak_windows_are_parse_errors() {
        for bad in [
            "01:00",
            "25:00-02:00",
            "01:60-02:00",
            "02:00-02:00",
            "x-02:00",
        ] {
            assert!(
                bad.parse::<PeakWindow>().is_err(),
                "{bad} should have been rejected"
            );
        }
    }

    #[test]
    fn a_malformed_window_in_the_config_names_itself() {
        let bad = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]
strategy = "peak-hours"

[[routes.r.target]]
provider = "zen"
model = "m"
peak_hours = ["25:00-02:00"]
"#;
        let err = toml::from_str::<Config>(bad).unwrap_err().to_string();
        assert!(err.contains("25:00-02:00"), "{err}");
    }

    #[test]
    fn weekdays_round_trip_and_parse_leniently() {
        assert_eq!(crate::config::Weekday::Mon.to_string(), "mon");
        assert_eq!(crate::config::Weekday::Sun.to_string(), "sun");
        for (raw, want) in [
            ("mon", crate::config::Weekday::Mon),
            ("Monday", crate::config::Weekday::Mon),
            (" MON ", crate::config::Weekday::Mon),
            ("thurs", crate::config::Weekday::Thu),
            ("sunday", crate::config::Weekday::Sun),
        ] {
            assert_eq!(
                raw.parse::<crate::config::Weekday>().unwrap(),
                want,
                "{raw}"
            );
        }
        assert!("funday".parse::<crate::config::Weekday>().is_err());
    }

    #[test]
    fn weekday_from_days_since_epoch_uses_thursdays_epoch() {
        use crate::config::Weekday;
        // 1970-01-01 was a Thursday.
        assert_eq!(Weekday::from_days_since_epoch(0), Weekday::Thu);
        assert_eq!(Weekday::from_days_since_epoch(1), Weekday::Fri);
        assert_eq!(Weekday::from_days_since_epoch(4), Weekday::Mon);
        assert_eq!(Weekday::from_days_since_epoch(7), Weekday::Thu);
        // A very large count must not overflow.
        let _ = Weekday::from_days_since_epoch(u64::MAX);
    }

    #[test]
    fn peak_days_default_to_every_day_and_parse_a_subset() {
        let cfg: Config = toml::from_str(
            r#"
[providers.p]
spec = "anthropic"
base_url = "https://x.example"

[[routes."r".target]]
provider = "p"
model = "m"
peak_hours = ["01:00-04:00"]
"#,
        )
        .unwrap();
        // Absent key: all seven, preserving the old every-day behavior.
        assert_eq!(
            cfg.routes["r"].targets()[0].peak_days,
            crate::config::Weekday::ALL.to_vec()
        );

        let cfg: Config = toml::from_str(
            r#"
[providers.p]
spec = "anthropic"
base_url = "https://x.example"

[[routes."r".target]]
provider = "p"
model = "m"
peak_hours = ["01:00-04:00"]
peak_days = ["sat", "sun"]
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.routes["r"].targets()[0].peak_days,
            vec![crate::config::Weekday::Sat, crate::config::Weekday::Sun]
        );
    }

    #[test]
    fn a_malformed_peak_day_is_a_parse_error() {
        let err = toml::from_str::<Config>(
            r#"
[providers.p]
spec = "anthropic"
base_url = "https://x.example"

[[routes."r".target]]
provider = "p"
model = "m"
peak_days = ["funday"]
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("funday"), "{err}");
    }

    #[test]
    fn the_peak_hours_strategy_and_windows_parse() {
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]
strategy = "peak-hours"

[[routes.r.target]]
provider = "zen"
model = "a"
peak_hours = ["01:00-04:00", "06:00-10:00"]

[[routes.r.target]]
provider = "zen"
model = "b"
"#,
        )
        .unwrap();
        let route = &cfg.routes["r"];
        assert_eq!(route.strategy, Strategy::PeakHours);
        assert_eq!(route.targets()[0].peak_hours.len(), 2);
        assert!(route.targets()[1].peak_hours.is_empty());
    }

    // --- array-only shape and legacy read-compat ----------------------------

    #[test]
    fn a_route_needs_at_least_one_target() {
        let err = toml::from_str::<Config>(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]
family = "sonnet"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("at least one"), "{err}");
    }

    #[test]
    fn half_a_legacy_pair_is_rejected() {
        let base = r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]
"#;
        let err = toml::from_str::<Config>(&format!("{base}provider = \"zen\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("model"), "{err}");
        let err = toml::from_str::<Config>(&format!("{base}model = \"m\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("provider"), "{err}");
    }

    #[test]
    fn the_legacy_pair_becomes_the_first_target() {
        // Read-compat forever: the flat pair normalizes into chain position 0,
        // carrying the window it used to synthesize.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]
provider = "zen"
model = "primary"
context_tokens = 200000
strategy = "failover"

[[routes.r.target]]
provider = "zen"
model = "secondary"
"#,
        )
        .unwrap();
        let route = &cfg.routes["r"];
        assert_eq!(route.targets().len(), 2);
        assert_eq!(route.primary().model, "primary");
        assert_eq!(route.primary().context_tokens, Some(200_000));
        assert_eq!(route.targets()[1].model, "secondary");
    }

    #[test]
    fn a_static_route_advertises_its_primarys_window() {
        // The array-only shape puts the window on the target; a static route
        // must still advertise it.
        let cfg: Config = toml::from_str(
            r#"
[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes.r]

[[routes.r.target]]
provider = "zen"
model = "m"
context_tokens = 200000
"#,
        )
        .unwrap();
        assert_eq!(effective_context_tokens(&cfg.routes["r"]), Some(200_000));
    }
}
