//! `turnpike config-edit` — the non-interactive write surface.
//!
//! The wizard's twin: same `edit::Doc`, same [`Plan`], same [`commit_doc`].
//! Everything here is a thin dispatcher over those, and the session it threads
//! through them is just the pair rendered as JSON.
//!
//! ## Why a session at all
//!
//! `setup` holds a `Doc` in memory for the whole run. A UI cannot: every click
//! is a separate process. So each invocation takes the *current session* on
//! stdin, applies exactly one operation, and prints the new session on stdout.
//! The caller — the desktop shell — holds that JSON between clicks and never
//! looks inside the document, which is what keeps comments alive: a UI that
//! parsed and re-rendered the TOML would drop every one of them.
//!
//! ## Refusals are exit 0
//!
//! A refused operation (a `failover` strategy on a route with one target, a
//! provider still referenced by a route) reports `"error"` in the reply and
//! leaves the session untouched. That is the wizard's own behavior — it prints
//! the reason and returns — and it is deliberately not a process failure: the
//! operation was named correctly and understood, the *document* is what says no.
//! Exit 1 is reserved for a malformed invocation or unparseable JSON.
//!
//! ## stdin in, stdout out
//!
//! The session arrives on stdin and departs on stdout, so stdout carries JSON
//! and nothing else. Any diagnostic goes through `tracing` to stderr — the same
//! split the wizard's prompts rely on. `default_log_filter` gives this command
//! `warn` for exactly that reason.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::Spec;
use crate::secrets::{self, StoreStatus};

use super::edit::{Doc, RouteDraft, TargetDraft};
use super::{commit_doc, Plan};

/// The wizard's staged work, in a form that survives JSON.
///
/// `Plan` itself is not `Serialize` — it holds `Secret`s, and a type that can be
/// written to a string is a type that can be written to a log by accident. This
/// mirror exists so the *session* can cross a pipe, and it is deliberately the
/// only place a plaintext key is rendered; the reply the desktop shell stores
/// carries it, and nothing that reaches the webview ever does.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PlanRepr {
    /// Slot name (`provider.zen`, `search.exa`) → plaintext.
    pub writes: std::collections::BTreeMap<String, String>,
    /// Slot names to remove at commit time.
    #[serde(default)]
    pub deletes: Vec<String>,
}

impl PlanRepr {
    fn from_plan(plan: &Plan) -> Self {
        Self {
            writes: plan
                .secret_writes
                .iter()
                .map(|(k, v)| (k.clone(), v.expose().to_string()))
                .collect(),
            deletes: plan.secret_deletes.clone(),
        }
    }

    fn to_plan(&self) -> Plan {
        let mut plan = Plan::default();
        for (name, value) in &self.writes {
            plan.stage_secret(name, value);
        }
        for name in &self.deletes {
            plan.stage_delete(name);
        }
        plan
    }
}

/// A document plus its staged secrets: the whole of what a UI session holds.
#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    /// The raw TOML, byte-for-byte as `Doc::as_str` renders it. Opaque to the
    /// caller — parsing it and writing it back is what loses comments.
    pub doc: String,
    #[serde(default)]
    pub plan: PlanRepr,
    /// The config path this session will be saved to.
    pub path: String,
}

/// The reply to one operation: the new session, or why it did not change.
#[derive(Debug, Serialize)]
pub struct Reply {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The redacted view of the session's *document*, for `--view`. Absent on
    /// every other op, so the bytes the other callers already see do not change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<crate::view::ConfigView>,
}

impl Reply {
    pub fn ok(session: Session) -> Self {
        Self {
            session: Some(session),
            error: None,
            view: None,
        }
    }

    /// A refused operation. The session is echoed back unchanged so the caller
    /// can keep its state without a second round trip.
    pub fn refused(session: Session, error: impl Into<String>) -> Self {
        Self {
            session: Some(session),
            error: Some(error.into()),
            view: None,
        }
    }

    /// Attach the rendered view to an otherwise-unchanged reply.
    ///
    /// A builder rather than an `ok_with_view(session, view)` constructor: the
    /// view is a *second* rendering of the same session, so the session field
    /// stays exactly what `ok` would have produced and a caller that ignores the
    /// view sees the reply it always saw.
    pub fn with_view(mut self, view: crate::view::ConfigView) -> Self {
        self.view = Some(view);
        self
    }
}

/// `--op`'s values, as clap sees them.
///
/// One flat enum of *every* operation rather than a nested subcommand tree: the
/// caller sends a JSON object either way, and a flat list keeps the desktop
/// side's dispatch table and this one lined up one-to-one.
pub const OPS: [&str; 23] = [
    "add-provider",
    "remove-provider",
    "set-provider",
    "set-provider-key-env",
    "set-provider-header",
    "add-route",
    "remove-route",
    "set-route",
    "set-strategy",
    "add-target",
    "remove-target",
    "move-target",
    "set-target",
    "set-target-enabled",
    "set-peak-hours",
    "set-search",
    "remove-search",
    "set-safeguards",
    "remove-safeguards",
    "stage-key",
    "stage-delete",
    "unstage-key",
    "save",
];

/// What `add-provider` carries.
#[derive(Debug, Deserialize)]
struct AddProvider {
    id: String,
    /// "anthropic" | "openai"
    spec: String,
    base_url: String,
}

#[derive(Debug, Deserialize)]
struct ById {
    id: String,
}

/// One scalar field of a provider.
#[derive(Debug, Deserialize)]
struct SetProvider {
    id: String,
    key: String,
    value: String,
}

#[derive(Debug, Deserialize)]
struct SetProviderKeyEnv {
    id: String,
    /// The environment variable name to point `api_key_env` at.
    env_var: String,
}

/// One `[providers.<id>.extra_headers]` entry.
#[derive(Debug, Deserialize)]
struct SetProviderHeader {
    id: String,
    /// The HTTP header name — the TOML key of the sub-table.
    name: String,
    /// `null` removes the entry, exactly as it does for `set-route`.
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AddRoute {
    id: String,
    provider: String,
    model: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    max_tokens: Option<u64>,
    #[serde(default)]
    context_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SetRoute {
    id: String,
    key: String,
    /// `null` removes the key (the same thing an empty answer does in the
    /// wizard), which is why this is not a plain `String`.
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SetStrategy {
    id: String,
    /// "static" | "load-balance" | "failover"
    strategy: String,
}

/// `deny_unknown_fields`: the same class `SetSearch` guards against. A caller
/// that sends a field this struct does not know (a newer window sending
/// `peak_hours` to an older CLI) must be refused, not told the write landed.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTarget {
    id: String,
    provider: String,
    model: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_tokens: Option<u64>,
    /// UTC peak windows, `HH:MM-HH:MM`. Omitted or empty writes no key.
    #[serde(default)]
    peak_hours: Option<Vec<String>>,
    /// Weekdays on which `peak_hours` apply (`mon`..`sun`). Omitted or all
    /// seven writes no key (all days, the default).
    #[serde(default)]
    peak_days: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct TargetRef {
    id: String,
    /// The **chain** index, which is the `target` array index: every model is a
    /// `[[routes.<id>.target]]` block, target 0 included.
    index: usize,
}

#[derive(Debug, Deserialize)]
struct SetTarget {
    id: String,
    index: usize,
    key: String,
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MoveTarget {
    id: String,
    /// Chain position to move, and where it lands. Both are `target` array
    /// indexes: every model is a `[[routes.<id>.target]]` block.
    from: usize,
    to: usize,
}

#[derive(Debug, Deserialize)]
struct SetTargetEnabled {
    id: String,
    /// Chain index, as everywhere else.
    index: usize,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct SetPeakHours {
    id: String,
    index: usize,
    /// `HH:MM-HH:MM` UTC windows. An empty list removes the key.
    windows: Vec<String>,
    /// Weekdays on which the windows apply (`mon`..`sun`). Omitted leaves the
    /// existing day list untouched; all seven removes it (the default).
    #[serde(default)]
    days: Option<Vec<String>>,
}

/// `deny_unknown_fields` here is the fix for the *class* of bug, not just its
/// instance: serde ignores what it does not know, so `api_key_env` — sent by the
/// window, absent from this struct — was dropped with a `rc=0`, `error: null`
/// reply, and a later Save reported success for a setting that never reached the
/// file. The window cannot notice what the parser silently discards; refusing
/// the call is what makes the next such gap visible.
///
/// Scoped to this struct deliberately. Widening it to all seventeen arg structs
/// is a behavior change of its own — a caller sending a stray field would move
/// from silently-ignored to refused — and this is the one with a demonstrated
/// drop.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetSearch {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    max_loops: Option<usize>,
    #[serde(default)]
    base_url: Option<String>,
    /// Name an env var for the key. Outranks the inline key, so
    /// `set_search_key_env` writes this and strips `api_key` in one edit.
    #[serde(default)]
    api_key_env: Option<String>,
    /// Remove the inline key instead of setting one. `stage-delete` is the
    /// other half — this only touches the document.
    #[serde(default)]
    clear_inline_key: bool,
}

/// `remove-search`'s arguments: there are none.
///
/// A real struct rather than a bare "is it `{}`" check, so the op goes through
/// `parse_args` like every sibling — an empty or malformed argument string is
/// then a refusal, not a silent no-op, which is the class of bug this op exists
/// to close. `deny_unknown_fields` on an empty struct means any field at all is
/// refused rather than dropped.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveSearch {}

/// `set-safeguards`'s arguments: the `[safeguards]` review block.
///
/// `clear_review_route` is a flag rather than a `null` value because
/// `Option<String>` conflates an omitted field with JSON `null` — both parse to
/// `None` — so without it there is no way to say "remove this key" (the same
/// role `SetSearch.clear_inline_key` plays). `deny_unknown_fields`: a field this
/// struct lacks must refuse, not vanish, per the `SetSearch` note above.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetSafeguards {
    #[serde(default)]
    review_route: Option<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    clear_review_route: bool,
}

/// `remove-safeguards`'s arguments: there are none. Same shape as
/// `RemoveSearch`, so any field at all is refused rather than dropped.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveSafeguards {}

#[derive(Debug, Deserialize)]
struct StageKey {
    /// Store slot name, not a provider id — `provider.zen`, `search.exa`.
    slot: String,
    value: String,
}

#[derive(Debug, Deserialize)]
struct StageDelete {
    slot: String,
}

/// Seed a session: the file if there is one, else the starter text **in
/// memory**.
///
/// The starter is never written here. That is the same rule `setup` follows: the
/// skeleton is the *editor's* starting text, not a config, so the first bytes on
/// disk are the ones a user actually filled in. `main::resolve_config` is the
/// same way now — it refuses a missing config instead of inventing one — but an
/// editor must not even reach that path: "I opened it to look" has to leave
/// nothing behind.
pub fn load(config: Option<PathBuf>) -> Result<Session> {
    let path = config
        .or_else(crate::config::default_config_path)
        .ok_or_else(|| anyhow::anyhow!("no config path available"))?;

    let doc_text = if path.exists() {
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
    } else {
        crate::config::default_config_text()
    };

    // Parse now so a session never starts from a document that cannot be one,
    // and normalize the route shape: a legacy flat `provider`/`model` pair is
    // migrated before the session is handed out, so the first `--view` and any
    // save already show and write `[[…target]]` blocks.
    let mut doc = Doc::parse(&doc_text).context("parsing the config")?;
    if let Err(e) = doc.migrate_legacy_routes() {
        // The typed layer still accepts the legacy shape, so a document we
        // cannot migrate is carried as-is rather than refusing the session.
        tracing::warn!("not migrating the config's route shape: {e:#}");
    }

    Ok(Session {
        doc: doc.as_str(),
        plan: PlanRepr::default(),
        path: path.display().to_string(),
    })
}

/// Apply one operation to a session and return the next one.
///
/// `save` is the odd one out: it writes and returns the session unchanged, for
/// the caller to discard. Every other op is pure with respect to the filesystem.
pub fn apply(op: &str, session: &Session, args: &str) -> Result<Reply> {
    // `save` is the only op that must not be reached through the document
    // edit path, so it is matched first and returns early.
    if op == "save" {
        return save(session).map(|()| Reply::ok(clone_session(session)));
    }

    let mut doc = Doc::parse(&session.doc).context("parsing the session document")?;
    let mut plan = session.plan.to_plan();

    // Every arm returns `Ok(None)` for "refused, session unchanged" and
    // `Ok(Some(reason))` for a refusal that has something to say. Refusals are
    // the wizard's, reproduced: the message comes from `Doc` where `Doc` owns
    // the rule, and is written here where the rule needs two pieces of state.
    let refusal: Option<String> = match op {
        "add-provider" => {
            let a: AddProvider = parse_args(args)?;
            match doc.add_provider(&a.id, spec_from(&a.spec)?, &a.base_url) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "remove-provider" => {
            let a: ById = parse_args(args)?;
            match doc.remove_provider(&a.id) {
                Ok(()) => {
                    // The key has no home without the provider. The wizard
                    // stages the same delete.
                    plan.stage_delete(&secrets::provider_key_name(&a.id));
                    None
                }
                Err(e) => Some(e.to_string()),
            }
        }
        "remove-search" => {
            // Parsed for real, not skipped. This op takes no fields, but going
            // through `parse_args` is what makes an empty or malformed argument
            // string an *error* rather than a silent no-op — the exact class of
            // drop this op was added to close. `ops_are_all_dispatched` sends it
            // `""` and relies on this refusing.
            let _: RemoveSearch = parse_args(args)?;
            // The slot is `search.<provider>`, so the provider has to be read
            // off the document — and read *before* the removal, because
            // afterwards the table is gone and the read would silently fall back
            // to the default, staging the wrong slot.
            //
            // This is where it differs from `remove-provider`, which reads
            // `a.id` from the *parsed args*. This op has no args, so the
            // document is the only thing left to read. `load_from_str` runs full
            // validation and can fail; the fallback is the wizard's own line for
            // the same read (`setup::mod`), and staging a delete for a slot that
            // does not exist is harmless. Reading it eagerly is safe because it
            // is only *used* on the `Ok` branch — a refused removal stages
            // nothing.
            let provider = crate::config::load_from_str(&doc.as_str())
                .map(|c| c.search.provider)
                .unwrap_or_else(|_| super::edit::search_defaults().provider);
            match doc.remove_search() {
                Ok(()) => {
                    // The key has no home without the block. The wizard stages
                    // the same delete.
                    plan.stage_delete(&secrets::search_key_name(&provider));
                    None
                }
                Err(e) => Some(e.to_string()),
            }
        }
        "set-provider" => {
            let a: SetProvider = parse_args(args)?;
            match doc.set_provider_scalar(&a.id, &a.key, value_for(&a.value)) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "set-provider-key-env" => {
            let a: SetProviderKeyEnv = parse_args(args)?;
            // One edit, and the store copy goes with it: `api_key_env` outranks
            // the inline key, so leaving a stored secret behind would keep
            // feeding a key the user has just stopped naming.
            match doc.set_provider_key_env(&a.id, &a.env_var) {
                Ok(()) => {
                    plan.stage_delete(&secrets::provider_key_name(&a.id));
                    None
                }
                Err(e) => Some(e.to_string()),
            }
        }
        "set-provider-header" => {
            let a: SetProviderHeader = parse_args(args)?;
            match a.value.as_deref() {
                // A `null` value means "remove", the same answer the wizard's
                // emptied prompt gives. `false` — the entry was not there — is a
                // refusal rather than a silent no-op, so the caller can tell an
                // edit that landed from one aimed at a name that has no entry.
                None => {
                    if doc.remove_provider_header(&a.id, &a.name) {
                        None
                    } else {
                        Some(format!(
                            "no extra header {:?} on provider {:?}",
                            a.name, a.id
                        ))
                    }
                }
                Some(v) => match doc.set_provider_header(&a.id, &a.name, v) {
                    Ok(()) => None,
                    Err(e) => Some(e.to_string()),
                },
            }
        }
        "add-route" => {
            let a: AddRoute = parse_args(args)?;
            let draft = RouteDraft {
                provider: a.provider,
                model: a.model,
                display_name: a.display_name,
                family: a.family,
                max_tokens: a.max_tokens,
                context_tokens: a.context_tokens,
            };
            match doc.add_route(&a.id, &draft) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "remove-route" => {
            let a: ById = parse_args(args)?;
            match doc.remove_route(&a.id) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "set-route" => {
            let a: SetRoute = parse_args(args)?;
            // A `null` value means "remove", which is how the wizard writes
            // `static` and how an emptied optional is stored.
            if a.value.is_none() {
                doc.remove_route_scalar_keeping_comment(&a.id, &a.key);
                None
            } else {
                match doc.set_route_scalar(&a.id, &a.key, value_for(a.value.as_deref().unwrap())) {
                    Ok(()) => None,
                    Err(e) => Some(e.to_string()),
                }
            }
        }
        "set-strategy" => {
            let a: SetStrategy = parse_args(args)?;
            set_strategy(&mut doc, &a.id, &a.strategy)
        }
        "add-target" => {
            let a: AddTarget = parse_args(args)?;
            let draft = TargetDraft {
                provider: a.provider,
                model: a.model,
                display_name: a.display_name,
                context_tokens: a.context_tokens,
                peak_hours: a.peak_hours.unwrap_or_default(),
                peak_days: a.peak_days,
            };
            match doc.add_route_target(&a.id, &draft) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "remove-target" => {
            let a: TargetRef = parse_args(args)?;
            match doc.remove_route_target(&a.id, a.index) {
                Ok(()) => {
                    // Removing a target can strand a non-`static` strategy on a
                    // one-enabled-target route — the state `doctor`'s
                    // `routes-strategy` lints. The wizard resets it; so does
                    // this (one definition on `Doc`).
                    doc.reset_stranded_strategy(&a.id);
                    None
                }
                Err(e) => Some(e.to_string()),
            }
        }
        "set-target" => {
            let a: SetTarget = parse_args(args)?;
            if a.value.is_none() {
                doc.remove_route_target_scalar(&a.id, a.index, &a.key);
                None
            } else {
                match doc.set_route_target_scalar(
                    &a.id,
                    a.index,
                    &a.key,
                    value_for(a.value.as_deref().unwrap()),
                ) {
                    Ok(()) => None,
                    Err(e) => Some(e.to_string()),
                }
            }
        }
        "move-target" => {
            let a: MoveTarget = parse_args(args)?;
            match doc.move_route_target(&a.id, a.from, a.to) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "set-target-enabled" => {
            let a: SetTargetEnabled = parse_args(args)?;
            match doc.set_route_target_enabled(&a.id, a.index, a.enabled) {
                Ok(()) => {
                    // Disabling the second enabled target strands a
                    // non-`static` strategy exactly like a removal does.
                    doc.reset_stranded_strategy(&a.id);
                    None
                }
                Err(e) => Some(e.to_string()),
            }
        }
        "set-peak-hours" => {
            let a: SetPeakHours = parse_args(args)?;
            match doc.set_route_target_peak_hours(&a.id, a.index, &a.windows, a.days.as_deref()) {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "set-search" => {
            let a: SetSearch = parse_args(args)?;
            set_search(&mut doc, &a)
        }
        "remove-safeguards" => {
            let _: RemoveSafeguards = parse_args(args)?;
            match doc.remove_safeguards() {
                Ok(()) => None,
                Err(e) => Some(e.to_string()),
            }
        }
        "set-safeguards" => {
            let a: SetSafeguards = parse_args(args)?;
            set_safeguards(&mut doc, &a)
        }
        "stage-key" => {
            let a: StageKey = parse_args(args)?;
            // Stage only. Stripping the inline key is the *commit's* job, after
            // the store write returned `Ok` — doing it here would destroy a
            // credential if the save never happened.
            plan.stage_secret(&a.slot, &a.value);
            None
        }
        "stage-delete" => {
            let a: StageDelete = parse_args(args)?;
            plan.stage_delete(&a.slot);
            None
        }
        "unstage-key" => {
            let a: StageDelete = parse_args(args)?;
            // Undo a stage with no document consequence: drop it from the plan.
            plan = without_slot(plan, &a.slot);
            None
        }
        other => anyhow::bail!("unknown op {other:?}; expected one of {}", OPS.join(", ")),
    };

    let next = Session {
        doc: doc.as_str(),
        plan: PlanRepr::from_plan(&plan),
        path: session.path.clone(),
    };

    Ok(match refusal {
        Some(reason) => Reply::refused(next, reason),
        None => Reply::ok(next),
    })
}

/// Commit the session: validate, back up, write the store, write the config.
///
/// The store is opened here rather than carried in the session, so a save always
/// sees the store as it is on disk now, not as it was when the session started.
fn save(session: &Session) -> Result<()> {
    let path = PathBuf::from(&session.path);
    let mut doc = Doc::parse(&session.doc).context("parsing the session document")?;
    // A session that predates the array-only shape still saves as arrays — but
    // a document the migrator cannot rewrite (an inline-table route) must still
    // save: the typed parser accepts the legacy shape, and refusing the save
    // would make a config loadable and editable but never saveable.
    if let Err(e) = doc.migrate_legacy_routes() {
        tracing::warn!("not migrating the config's route shape: {e:#}");
    }
    let mut store = secrets::open(&path);
    if let StoreStatus::Unavailable(reason) = &store.status {
        let root = if store.root.as_os_str().is_empty() {
            "~/.turnpike".to_string()
        } else {
            store.root.display().to_string()
        };
        anyhow::bail!(
            "the secret store at {root} cannot be used ({reason}) — \
             move it aside and re-run `turnpike setup`"
        );
    }

    // The inline-key migration, in the only order that is safe: the store write
    // happens inside `commit_doc`, and the strip is what makes the stored key
    // the one that resolves. Doing the strip first is the data-loss bug the
    // module docs describe.
    let plan = session.plan.to_plan();
    for slot in plan.secret_writes.keys() {
        if let Some(provider) = slot.strip_prefix("provider.") {
            doc.remove_provider_inline_key_keeping_comment(provider);
        }
    }

    // The report is dropped rather than printed, because this stdout is the JSON
    // reply and nothing else: `apply` sends it straight to the desktop shell,
    // which parses it as one object. The shell re-renders the view itself, so
    // there is nothing here for a human to read. A prose line ahead of the JSON
    // is a save the desktop reports as failed having in fact written the file.
    commit_doc(&doc, &plan, &path, &mut store, false).map(|_| ())
}

/// The wizard's `set_strategy`, minus the prompts.
///
/// The 2-**enabled**-target rule is reproduced rather than delegated: `Doc`
/// has no opinion about strategies, so the rule lives with whoever holds the
/// target count. Counting enabled entries (not blocks) is what makes this
/// agree with the wizard, the desktop and `doctor`.
fn set_strategy(doc: &mut Doc, id: &str, strategy: &str) -> Option<String> {
    if strategy == "static" {
        // Static is the schema default, so it is written by *removing* the key.
        doc.remove_route_scalar_keeping_comment(id, "strategy");
        return None;
    }
    if !super::edit::STRATEGIES.contains(&strategy) {
        return Some(format!(
            "{strategy:?} is not a strategy — expected one of {}",
            super::edit::STRATEGIES.join(", ")
        ));
    }
    let enabled = doc
        .route_target_states(id)
        .iter()
        .filter(|(_, _, enabled)| *enabled)
        .count();
    if enabled < 2 {
        return Some(format!(
            "{strategy:?} needs at least 2 enabled targets to differ from \"static\" — \
             this route has {enabled}; add or enable another target first"
        ));
    }
    match doc.set_route_scalar(id, "strategy", strategy) {
        Ok(()) => None,
        Err(e) => Some(e.to_string()),
    }
}

/// `[search]`'s scalars, each applied independently.
///
/// Creating the block is a side effect of naming a field: the first
/// `set_search_scalar` is what calls `ensure_table`, so this op is also *how* a
/// config with no `[search]` block gets one. The caller therefore names the
/// engine it wants — the window's Add button sends `searxng` — because the schema
/// default is `exa`, and an `exa` block with no key is a block that exists and
/// cannot run: `SearchManager::from_config` returns `None` for it, so server
/// tools are stripped. The view renders that state rather than reporting the block
/// absent, so the panel stays editable — but naming the keyless engine is still
/// what makes a first Add produce a block that actually runs.
///
/// Refuses an argument object with nothing in it. Every arm below is `if let
/// Some`, so an empty object would fall through all of them, change nothing and
/// report success — the silent no-op this module's ops exist to refuse, and the
/// reason the window's Add path could do nothing at all while looking like it
/// worked.
fn set_search(doc: &mut Doc, a: &SetSearch) -> Option<String> {
    if a.provider.is_none()
        && a.max_loops.is_none()
        && a.base_url.is_none()
        && a.api_key_env.is_none()
        && !a.clear_inline_key
    {
        return Some(
            "set-search needs at least one of provider, max_loops, base_url, \
             api_key_env or clear_inline_key"
                .to_string(),
        );
    }
    if a.clear_inline_key {
        doc.remove_search_inline_key_keeping_comment();
    }
    if let Some(provider) = &a.provider {
        if let Err(e) = doc.set_search_scalar("provider", provider.as_str()) {
            return Some(e.to_string());
        }
    }
    if let Some(loops) = a.max_loops {
        if let Err(e) = doc.set_search_scalar("max_loops", loops as i64) {
            return Some(e.to_string());
        }
    }
    if let Some(base) = &a.base_url {
        if let Err(e) = doc.set_search_scalar("base_url", base.as_str()) {
            return Some(e.to_string());
        }
    }
    // Last, and through `set_search_key_env` rather than `set_search_scalar`:
    // `api_key_env` outranks the inline key, so writing it as a plain scalar
    // would leave an `api_key` behind to shadow it. Last because the provider is
    // what makes the env-var name *mean* something — pinning the order keeps a
    // same-op `provider` change from landing after the key that belongs to it.
    if let Some(var) = &a.api_key_env {
        if let Err(e) = doc.set_search_key_env(var) {
            return Some(e.to_string());
        }
    }
    None
}

/// Set the `[safeguards]` scalars, creating the table if absent.
///
/// Refuses an empty object for the same reason `set_search` does: every arm is
/// `if let`, so an argument object with nothing in it would change nothing and
/// report success. No route-id validation here — `config::validate` stays its
/// two rules and a stale/typo'd `review_route` is writer-legal; `doctor`'s
/// `safeguards-review` is what reports it (and the window must be able to read
/// back and fix one).
fn set_safeguards(doc: &mut Doc, a: &SetSafeguards) -> Option<String> {
    if a.review_route.is_none() && a.timeout_secs.is_none() && !a.clear_review_route {
        return Some(
            "set-safeguards needs at least one of review_route, timeout_secs or \
             clear_review_route"
                .to_string(),
        );
    }
    if let Some(route) = &a.review_route {
        if route.trim().is_empty() {
            return Some(
                "review_route must not be empty — send clear_review_route to turn the review off"
                    .to_string(),
            );
        }
    }
    if a.clear_review_route {
        doc.remove_safeguards_scalar_keeping_comment("review_route");
    }
    if let Some(route) = &a.review_route {
        if let Err(e) = doc.set_safeguards_scalar("review_route", route.as_str()) {
            return Some(e.to_string());
        }
    }
    if let Some(secs) = a.timeout_secs {
        if let Err(e) = doc.set_safeguards_scalar("timeout_secs", secs as i64) {
            return Some(e.to_string());
        }
    }
    None
}

/// Drop a slot from the plan entirely — both halves of it.
fn without_slot(mut plan: Plan, slot: &str) -> Plan {
    plan.secret_writes.remove(slot);
    plan.secret_deletes.retain(|n| n != slot);
    plan
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: &str) -> Result<T> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        anyhow::bail!("this op needs arguments as a JSON object");
    }
    serde_json::from_str(trimmed).context("parsing the op arguments")
}

fn spec_from(name: &str) -> Result<Spec> {
    match name {
        "anthropic" => Ok(Spec::Anthropic),
        "openai" => Ok(Spec::Openai),
        other => {
            anyhow::bail!("{other:?} is not a wire spec — expected \"anthropic\" or \"openai\"")
        }
    }
}

/// A JSON scalar as a `toml_edit` value.
///
/// Typed scalars are tried before the string fallback — integers first, then
/// booleans — so `max_loops`/`context_tokens` land as integers and
/// `cache_affinity` (the schema's first route-level bool) lands as a bool,
/// rather than as strings `config::load_from_str` would reject at commit, far
/// from the op that wrote them.
fn value_for(raw: &str) -> toml_edit::Value {
    if let Ok(n) = raw.parse::<i64>() {
        return n.into();
    }
    match raw {
        "true" => true.into(),
        "false" => false.into(),
        _ => raw.into(),
    }
}

/// A session as a fresh value, for ops that do not change it.
fn clone_session(session: &Session) -> Session {
    Session {
        doc: session.doc.clone(),
        plan: PlanRepr {
            writes: session.plan.writes.clone(),
            deletes: session.plan.deletes.clone(),
        },
        path: session.path.clone(),
    }
}

/// Whether this session would be accepted by `config::validate`, and why not.
///
/// The caller shows this beside the Save button, so the gate is visible *before*
/// it refuses rather than as a surprise. It is the same `Doc::validated` the
/// commit calls — a second implementation here would be a second answer.
pub fn validation(session: &Session) -> Option<String> {
    let doc = match Doc::parse(&session.doc) {
        Ok(d) => d,
        Err(e) => return Some(e.to_string()),
    };
    doc.validated().err().map(|e| format!("{e:#}"))
}

/// The redacted view of the session's **document**, not of the file on disk.
///
/// This is what lets the window render a config that has never been saved.
/// `turnpike config` reads the file, and on a first run there is no file — so a
/// window that opened the editor merely to look would have nothing to show, and
/// the whole editor would be unreachable behind that emptiness.
///
/// Deliberately **not** `config::load_from_str`: that runs `validate`, and the
/// one document this must render above all others is the starter skeleton, which
/// has no providers yet and so is a validation *failure* by design. Parsing
/// alone renders it — an empty provider list is exactly what the window needs to
/// see in order to offer the walkthrough that fills it in. A malformed document
/// still fails here, which is the error the caller wants.
///
/// The store is opened against the *session's* path so a key that only the
/// encrypted store can supply reports its real tier rather than "missing". On a
/// first run that path does not exist, and `secrets::open` treats a missing
/// `master.key` and `secrets.toml` as the ordinary empty store rather than an
/// error — which is exactly the right answer for a config nobody has saved yet.
pub fn view(session: &Session) -> Result<crate::view::ConfigView> {
    let path = std::path::Path::new(&session.path);
    let mut cfg: crate::config::Config =
        toml::from_str(&session.doc).context("parsing the session's document")?;
    let store = secrets::open(path);
    secrets::hydrate(&mut cfg, &store);
    // Presence is read off the *document*, which the session holds verbatim: the
    // parsed config cannot say whether a `[search]` or `[safeguards]` table was
    // there at all.
    Ok(crate::view::build(
        path,
        &cfg,
        crate::view::document_declares_search(&session.doc),
        crate::view::document_declares_safeguards(&session.doc),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemoryStore;
    use crate::secrets::StoreCtx;
    use crate::setup::prompt::tests::ScriptedPrompt;
    use crate::setup::{run_with, SetupOptions};

    fn temp_path(tag: &str) -> PathBuf {
        crate::secrets::tests::temp_root(tag).join("config.toml")
    }

    fn memory_store() -> StoreCtx {
        let root = crate::secrets::tests::temp_root("cli-store").join(".turnpike");
        StoreCtx::with_store("deadbeefdeadbeef", root, Box::new(MemoryStore::new("fake")))
    }

    /// A session on the populated fixture, not the production skeleton.
    ///
    /// Every op these tests drive (a route scalar, a target, a provider key
    /// slot, a `[search]` var) names something that only exists once a document
    /// has been filled in, and they all assert the *edited* document still
    /// validates — which the skeleton cannot, since it defines no providers.
    /// See `edit::Doc::fixture`.
    fn starter_session(tag: &str) -> Session {
        Session {
            doc: Doc::fixture().unwrap().as_str(),
            plan: PlanRepr::default(),
            path: temp_path(tag).display().to_string(),
        }
    }

    /// A session on the *empty skeleton* — the document `load()` seeds when no
    /// config exists yet.
    ///
    /// Only for subjects where "absent"/"first run" is the question: the
    /// skeleton defines no providers, so nothing that edits and then validates
    /// can use it. Every other test wants `starter_session`.
    fn skeleton_session(tag: &str) -> Session {
        Session {
            doc: Doc::starter().unwrap().as_str(),
            plan: PlanRepr::default(),
            path: temp_path(tag).display().to_string(),
        }
    }

    /// Apply a chain of ops, unwrapping each reply.
    fn chain(session: &Session, ops: &[(&str, &str)]) -> Session {
        let mut cur = clone_session(session);
        for (op, args) in ops {
            let reply = apply(op, &cur, args).unwrap();
            assert!(
                reply.error.is_none(),
                "op {op} was refused: {:?}",
                reply.error
            );
            cur = reply.session.unwrap();
        }
        cur
    }

    #[test]
    fn ops_are_all_dispatched() {
        // A cheap guard against the dispatch table and `OPS` drifting: every
        // advertised op must be recognized, and an unadvertised one must not be.
        let session = starter_session("ops-known");
        for op in OPS {
            // No args: the op will fail to parse its arguments, which is an
            // error, not "unknown op" — those are different failures and the
            // distinction is what this asserts. `save` takes no arguments at
            // all, so it succeeds here; what matters is that it does not
            // answer "unknown op".
            if matches!(op, "save") {
                continue;
            }
            let err = apply(op, &session, "").unwrap_err().to_string();
            assert!(
                !err.contains("unknown op"),
                "{op} is advertised but not dispatched"
            );
        }
        let err = apply("not-an-op", &session, "{}").unwrap_err().to_string();
        assert!(err.contains("unknown op"), "unexpected: {err}");
    }

    #[test]
    fn load_seeds_from_the_starter_without_writing_it() {
        let path = temp_path("load-fresh");
        let session = load(Some(path.clone())).unwrap();
        assert_eq!(session.doc, crate::config::default_config_text());
        assert!(
            !path.exists(),
            "loading a session for a missing config wrote a file"
        );
    }

    #[test]
    fn load_reads_an_existing_config_verbatim() {
        let path = temp_path("load-existing");
        let body = "# a comment that must survive\n[server]\nlisten = \"127.0.0.1:9000\"\n";
        std::fs::write(&path, body).unwrap();
        let session = load(Some(path)).unwrap();
        assert_eq!(session.doc, body);
    }

    /// `load` normalizes a legacy flat-pair route before the session is handed
    /// out, so a caller's first `--view` and any later save are already
    /// array-shaped. The typed layer would still read it either way; this is
    /// about what a *writer* emits.
    #[test]
    fn load_normalizes_a_legacy_route_into_target_blocks() {
        let path = temp_path("load-legacy");
        std::fs::write(
            &path,
            r#"[providers.zen]
spec = "anthropic"
base_url = "https://opencode.ai/zen"

[routes."legacy"]
family = "sonnet"
provider = "zen"
model = "claude-sonnet-4-5"
"#,
        )
        .unwrap();

        let session = load(Some(path)).unwrap();
        let parsed: toml::Value = toml::from_str(&session.doc).unwrap();
        let route = parsed
            .get("routes")
            .and_then(|r| r.get("legacy"))
            .and_then(|r| r.as_table())
            .expect("the legacy route table");
        assert!(
            !route.contains_key("provider") && !route.contains_key("model"),
            "the flat pair survived `load`:\n{}",
            session.doc
        );
        let targets = route
            .get("target")
            .and_then(|t| t.as_array())
            .expect("the migrated chain");
        assert_eq!(targets.len(), 1);
        assert_eq!(
            targets[0].get("provider").and_then(|v| v.as_str()),
            Some("zen")
        );
        assert_eq!(
            targets[0].get("model").and_then(|v| v.as_str()),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(
            route.get("family").and_then(|v| v.as_str()),
            Some("sonnet"),
            "route-level scalars stay at route level"
        );
    }

    #[test]
    fn move_target_reorders_the_chain() {
        let session = starter_session("move-target");
        // The fixture's route has one target; add a second, then move it to
        // the front. Both indexes are `target` array indexes.
        let session = chain(
            &session,
            &[
                (
                    "add-target",
                    r#"{"id":"claude-opus-5","provider":"zen-go","model":"m-extra"}"#,
                ),
                ("move-target", r#"{"id":"claude-opus-5","from":1,"to":0}"#),
            ],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        let chain = cfg.routes["claude-opus-5"].targets();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].provider, "zen-go");
        assert_eq!(chain[0].model, "m-extra");
        assert_eq!(chain[1].model, "claude-opus-4-1");
    }

    #[test]
    fn set_peak_hours_writes_and_clears_the_windows() {
        let session = starter_session("peak-hours-op");
        let session = chain(
            &session,
            &[(
                "set-peak-hours",
                r#"{"id":"claude-opus-5","index":0,"windows":["01:00-04:00","06:00-10:00"]}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        let windows = &cfg.routes["claude-opus-5"].targets()[0].peak_hours;
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[1].to_string(), "06:00-10:00");

        // An empty list removes the key rather than writing `peak_hours = []`.
        let session = chain(
            &session,
            &[(
                "set-peak-hours",
                r#"{"id":"claude-opus-5","index":0,"windows":[]}"#,
            )],
        );
        assert!(
            !session.doc.contains("peak_hours"),
            "an empty list should drop the key:\n{}",
            session.doc
        );
    }

    #[test]
    fn add_target_carries_peak_hours() {
        let session = starter_session("add-target-peak");
        let session = chain(
            &session,
            &[(
                "add-target",
                r#"{"id":"claude-sonnet-5","provider":"zen-go","model":"m-b","peak_hours":["22:00-02:00"]}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        let chain = cfg.routes["claude-sonnet-5"].targets();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1].peak_hours.len(), 1);
        assert_eq!(chain[1].peak_hours[0].to_string(), "22:00-02:00");
    }

    #[test]
    fn set_target_enabled_round_trips() {
        let session = starter_session("target-enabled");
        let session = chain(
            &session,
            &[(
                "set-target-enabled",
                r#"{"id":"claude-sonnet-5","index":0,"enabled":false}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert!(!cfg.routes["claude-sonnet-5"].targets()[0].enabled);

        // Enabling removes the key: it is the schema's default.
        let session = chain(
            &session,
            &[(
                "set-target-enabled",
                r#"{"id":"claude-sonnet-5","index":0,"enabled":true}"#,
            )],
        );
        assert!(!session.doc.contains("enabled"), "{}", session.doc);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert!(cfg.routes["claude-sonnet-5"].targets()[0].enabled);
    }

    #[test]
    fn a_malformed_peak_window_is_refused_and_the_session_is_untouched() {
        let session = starter_session("peak-hours-bad");
        let reply = apply(
            "set-peak-hours",
            &session,
            r#"{"id":"claude-opus-5","index":0,"windows":["9am-noon"]}"#,
        )
        .unwrap();
        let error = reply.error.expect("a malformed window is refused");
        // The message names the offending half (`"9am"`), not the whole window.
        assert!(error.contains("9am"), "got: {error}");
        assert_eq!(
            reply.session.unwrap().doc,
            session.doc,
            "a refused op must leave the session byte-identical"
        );
    }

    /// **The equivalence property.** The same edits, driven through the wizard
    /// and through `config-edit`, must produce the same bytes.
    ///
    /// This is the condition on which the whole feature is acceptable: a UI that
    /// writes a *different* config from the wizard — dropping comments,
    /// reordering, omitting a key — is the thing `docs/desktop.md` argued
    /// against. If this test cannot be written for some future op, that op must
    /// not be added.
    #[test]
    fn wizard_and_cli_produce_the_same_bytes() {
        // The wizard's path: `ScriptedPrompt` answers the prompts, and the same
        // `Doc` comes out the other end.
        let wizard_path = temp_path("equiv-wizard");
        // `choose` numbers its options 1..=len, so these are the digits a user
        // actually presses, in the order `run_with` asks them:
        //   "1"       What next?               → Providers
        //   "1"       Providers:               → Add
        //   "2"       Wire spec:               → openai
        //   id, url   Provider id, Base URL
        //   "4"       Providers:               → Back
        //   "2"       What next?               → Routes
        //   "1"       Routes:                  → Add
        //   id        Client-facing route id
        //   "2"       Upstream provider?       → openrouter (zen is 1)
        //   model     Upstream model id
        //   ""        Display name (blank to omit)
        //   "4"       Family tier:             → haiku
        //   "200000"  context_tokens
        //   ""        max_tokens (blank to omit)
        //   ""        Add an upstream target?  → no (the default)
        //   "4"       Routes:                  → Back
        //   "6"       What next?               → Save & exit
        let answers = vec![
            "1",
            "1",
            "2",
            "openrouter",
            "https://openrouter.ai/api",
            "4",
            "2",
            "1",
            "qwen-coder",
            "2",
            "anthropic/claude-haiku-4.5",
            "",
            "4",
            "200000",
            "",
            "",
            "4",
            "6",
        ];
        let mut prompt = ScriptedPrompt::new(&answers);
        run_with(
            SetupOptions {
                config: Some(wizard_path.clone()),
                no_validate: false,
            },
            true,
            &mut prompt,
        )
        .unwrap();
        let wizard_bytes = std::fs::read_to_string(&wizard_path).unwrap();

        // The CLI's path: the same edits, one op at a time — seeded from the
        // *skeleton*, which is what the wizard's `load()` starts from on a path
        // that does not exist yet. A fixture here would compare two documents
        // that were never the same to begin with.
        let session = skeleton_session("equiv-cli");
        let session = chain(
            &session,
            &[
                (
                    "add-provider",
                    r#"{"id":"openrouter","spec":"openai","base_url":"https://openrouter.ai/api"}"#,
                ),
                (
                    "add-route",
                    r#"{"id":"qwen-coder","provider":"openrouter",
                        "model":"anthropic/claude-haiku-4.5","family":"haiku",
                        "context_tokens":200000}"#,
                ),
            ],
        );
        let cli_bytes = session.doc;

        assert_eq!(
            wizard_bytes, cli_bytes,
            "the wizard and config-edit disagree — one of them is not the same writer\n\
             --- wizard ---\n{wizard_bytes}\n--- cli ---\n{cli_bytes}"
        );
    }

    #[test]
    fn a_refused_op_leaves_the_session_byte_identical() {
        let session = chain(
            &starter_session("refuse-strategy"),
            &[(
                "add-provider",
                r#"{"id":"zen2","spec":"anthropic","base_url":"https://example.test"}"#,
            )],
        );
        // One target, so a non-static strategy must be refused, not written.
        let reply = apply(
            "set-strategy",
            &session,
            r#"{"id":"claude-sonnet-5","strategy":"failover"}"#,
        )
        .unwrap();
        assert!(reply.error.is_some(), "the 2-target rule did not fire");
        assert_eq!(reply.session.unwrap().doc, session.doc);

        // A provider a route references cannot be removed either.
        let reply = apply("remove-provider", &session, r#"{"id":"zen"}"#).unwrap();
        assert!(
            reply.error.as_deref().unwrap_or("").contains("route"),
            "expected the routes-using refusal, got {:?}",
            reply.error
        );
    }

    #[test]
    fn removing_a_target_resets_a_stranded_strategy() {
        let session = chain(
            &starter_session("strand"),
            &[
                (
                    "add-provider",
                    r#"{"id":"backup","spec":"openai","base_url":"https://backup.test"}"#,
                ),
                (
                    "add-target",
                    r#"{"id":"claude-sonnet-5","provider":"backup","model":"gpt-5"}"#,
                ),
                (
                    "set-strategy",
                    r#"{"id":"claude-sonnet-5","strategy":"failover"}"#,
                ),
            ],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.routes["claude-sonnet-5"].targets().len(), 2);

        let session = chain(
            &session,
            &[("remove-target", r#"{"id":"claude-sonnet-5","index":0}"#)],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        let route = &cfg.routes["claude-sonnet-5"];
        assert_eq!(route.targets().len(), 1);
        assert_eq!(
            route.strategy,
            crate::config::Strategy::Static,
            "a stranded strategy was left on a 1-target route"
        );
    }

    #[test]
    fn staging_a_key_does_not_strip_the_inline_key() {
        // The document keeps its inline key until the *save* has stored the new
        // one. Staging is not writing.
        let mut session = starter_session("stage-only");
        let with_inline = "# k\n[providers.zen]\nspec = \"anthropic\"\n\
                           base_url = \"https://opencode.ai/zen\"\napi_key = \"sk-inline\"\n";
        session.doc = with_inline.to_string();
        let reply = apply(
            "stage-key",
            &session,
            r#"{"slot":"provider.zen","value":"sk-stored"}"#,
        )
        .unwrap();
        let next = reply.session.unwrap();
        assert!(
            next.doc.contains("sk-inline"),
            "staging stripped the inline key before anything was stored"
        );
        assert_eq!(next.plan.writes.get("provider.zen").unwrap(), "sk-stored");
    }

    #[test]
    fn saving_writes_the_store_before_stripping_the_inline_key() {
        // The migration invariant, end to end: after a save the key is in the
        // store, the document names the store's slot, and the plaintext is
        // nowhere in the file.
        let path = temp_path("migrate");
        let body = "# header\n[providers.zen]\nspec = \"anthropic\"\n\
                    base_url = \"https://opencode.ai/zen\"\napi_key = \"sk-inline\"\n";
        std::fs::write(&path, body).unwrap();

        let mut session = load(Some(path.clone())).unwrap();
        let reply = apply(
            "stage-key",
            &session,
            r#"{"slot":"provider.zen","value":"sk-stored"}"#,
        )
        .unwrap();
        session = reply.session.unwrap();

        // Save through the real path, with the memory store standing in for the
        // file store so no key touches the disk.
        let doc = Doc::parse(&session.doc).unwrap();
        let plan = session.plan.to_plan();
        let mut doc = doc;
        doc.remove_provider_inline_key_keeping_comment("zen");
        let mut store = memory_store();
        commit_doc(&doc, &plan, &path, &mut store, false).unwrap();

        assert_eq!(store.get("provider.zen").unwrap().expose(), "sk-stored");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("sk-inline"), "the old key survived");
        assert!(!written.contains("sk-stored"), "the new key leaked");
        assert!(written.contains("# header"), "the comment was dropped");
    }

    #[test]
    fn unstage_key_clears_both_halves_of_the_plan() {
        let session = starter_session("unstage");
        let session = chain(
            &session,
            &[("stage-key", r#"{"slot":"provider.zen","value":"sk-x"}"#)],
        );
        assert!(!session.plan.writes.is_empty());

        let reply = apply("unstage-key", &session, r#"{"slot":"provider.zen"}"#).unwrap();
        let next = reply.session.unwrap();
        assert!(next.plan.writes.is_empty());
        assert!(next.plan.deletes.is_empty());
        // And it changed nothing in the document.
        assert_eq!(next.doc, session.doc);
    }

    #[test]
    fn set_provider_key_env_also_clears_the_stored_key() {
        // The env var outranks the store, so naming one must stop the store from
        // answering — otherwise a key the user just stopped naming keeps being
        // sent.
        let session = chain(
            &starter_session("env-key"),
            &[(
                "set-provider-key-env",
                r#"{"id":"zen","env_var":"ZEN_API_KEY"}"#,
            )],
        );
        assert_eq!(session.plan.deletes, vec!["provider.zen".to_string()]);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(
            cfg.providers["zen"].api_key_env.as_deref(),
            Some("ZEN_API_KEY")
        );
    }

    #[test]
    fn set_route_with_a_null_value_removes_the_key() {
        // How the UI clears an optional, and — since `static` is the schema
        // default — how it writes a strategy of `static`.
        let session = chain(
            &starter_session("null-scalar"),
            &[(
                "set-route",
                r#"{"id":"claude-sonnet-5","key":"strategy","value":null}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(
            cfg.routes["claude-sonnet-5"].strategy,
            crate::config::Strategy::Static
        );
        // The starter's strategy key was there; removing it must not have taken
        // the table with it.
        assert!(cfg.routes.contains_key("claude-sonnet-5"));
    }

    /// Issue 3's live path: `zen-go` needs `x-opencode-session` to be accepted
    /// at all, and before this op existed nothing in the CLI or the window could
    /// write one.
    ///
    /// Asserted on the **reloaded config**, not on the reply's error — a field
    /// name the arg struct does not carry is dropped by serde and comes back as
    /// `error: null`, which is exactly how the `set-search` bug above hid.
    #[test]
    fn set_provider_header_lands_in_the_document() {
        let session = chain(
            &starter_session("header-set"),
            &[(
                "set-provider-header",
                r#"{"id":"zen-go","name":"x-opencode-session","value":"tok-abc"}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(
            cfg.providers["zen-go"]
                .extra_headers
                .get("x-opencode-session"),
            Some(&"tok-abc".to_string()),
            "the header did not reach the document"
        );
    }

    /// `null` removes, the same answer `set-route` gives for an optional — and
    /// the removal is observable in the reloaded config, not just in the reply.
    #[test]
    fn set_provider_header_with_a_null_value_removes_the_entry() {
        let session = chain(
            &starter_session("header-null"),
            &[
                (
                    "set-provider-header",
                    r#"{"id":"zen-go","name":"x-opencode-session","value":"tok"}"#,
                ),
                (
                    "set-provider-header",
                    r#"{"id":"zen-go","name":"x-opencode-session","value":null}"#,
                ),
            ],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert!(
            cfg.providers["zen-go"].extra_headers.is_empty(),
            "the entry survived its removal"
        );
        // …and the emptied sub-table went with it.
        assert!(
            !session.doc.contains("extra_headers"),
            "empty sub-table left in the document:\n{}",
            session.doc
        );
    }

    /// Removing a name that has no entry is a **refusal**, not a no-op.
    ///
    /// The window has to be able to tell an edit that landed from one aimed at
    /// something that was not there — a silent success would leave the UI
    /// claiming a header is gone while it is still on the wire.
    #[test]
    fn removing_a_header_that_is_not_there_is_refused() {
        let session = starter_session("header-absent");
        let reply = apply(
            "set-provider-header",
            &session,
            r#"{"id":"zen-go","name":"x-nope","value":null}"#,
        )
        .unwrap();

        let err = reply.error.expect("an absent header should be refused");
        assert!(err.contains("x-nope"), "got: {err}");
        assert!(err.contains("zen-go"), "got: {err}");
        // The session still comes back, unchanged — a refusal is not a failure
        // to answer.
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    /// An unknown provider is refused by the writer, and the reply carries it.
    #[test]
    fn setting_a_header_on_an_unknown_provider_is_refused() {
        let session = starter_session("header-noprovider");
        let reply = apply(
            "set-provider-header",
            &session,
            r#"{"id":"nobody","name":"x-foo","value":"v"}"#,
        )
        .unwrap();

        let err = reply.error.expect("an unknown provider should be refused");
        assert!(err.contains("nobody"), "got: {err}");
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    /// A value is a credential (`x-opencode-session` carries a subscription
    /// token) and must never ride back in the reply's redacted view — the view
    /// reports header *names* only.
    #[test]
    fn the_reply_view_never_carries_a_header_value() {
        let session = chain(
            &starter_session("header-redact"),
            &[(
                "set-provider-header",
                r#"{"id":"zen-go","name":"x-opencode-session","value":"tok-SENTINEL"}"#,
            )],
        );
        let view = view(&session).unwrap();
        let rendered = format!("{view:?}");
        assert!(
            !rendered.contains("tok-SENTINEL"),
            "a header value crossed the redaction boundary:\n{rendered}"
        );
        assert!(
            rendered.contains("x-opencode-session"),
            "the header name should still be reported:\n{rendered}"
        );
    }

    #[test]
    fn numeric_arguments_land_as_numbers_not_strings() {
        // `value_for` tries integers first. If it did not, `max_loops` would be
        // written as `"5"` and `validate` would reject the config — a failure
        // that would surface far from the op that caused it.
        let session = chain(
            &starter_session("numeric"),
            &[("set-search", r#"{"provider":"searxng","max_loops":3}"#)],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.search.max_loops, 3);
        assert_eq!(cfg.search.provider, "searxng");
    }

    #[test]
    fn bool_arguments_land_as_bools_not_strings() {
        // `cache_affinity` is the schema's first route-level bool. Left to the
        // string fallback, `value_for` would write `cache_affinity = "true"`,
        // and the failure would surface at commit as a generic validation
        // error naming no key — the same trap the numeric test pins.
        let session = chain(
            &starter_session("bool-scalar"),
            &[(
                "set-route",
                r#"{"id":"claude-sonnet-5","key":"cache_affinity","value":"true"}"#,
            )],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert!(cfg.routes["claude-sonnet-5"].cache_affinity);
    }

    /// **The regression test for the live bug.** The window sent
    /// `onSearch({ api_key_env })`, `SetSearch` had no such field, serde dropped
    /// it, and the reply came back `error: null` — so the assertion has to be on
    /// the *reloaded config*, not on the reply's error. Asserting on the error
    /// would have passed throughout, which is exactly how this hid.
    #[test]
    fn set_search_env_var_lands_in_the_document() {
        let session = chain(
            &starter_session("search-env"),
            &[("set-search", r#"{"api_key_env":"EXA_API_KEY"}"#)],
        );
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(
            cfg.search.api_key_env.as_deref(),
            Some("EXA_API_KEY"),
            "api_key_env did not reach the document"
        );
    }

    /// And it strips a stale inline key in the same edit: `api_key_env` outranks
    /// `api_key`, so leaving one behind would shadow the var just named — and
    /// leave a plaintext secret in the file.
    #[test]
    fn set_search_env_var_strips_an_inline_key() {
        let mut session = starter_session("search-env-strip");
        session.doc = "[server]\nlisten = \"127.0.0.1:8710\"\n\n\
                       [providers.zen]\nspec = \"anthropic\"\nbase_url = \"https://x\"\n\n\
                       [search]\nprovider = \"exa\"\napi_key = \"sk-inline\"\n"
            .to_string();

        let session = chain(
            &session,
            &[("set-search", r#"{"api_key_env":"EXA_API_KEY"}"#)],
        );
        assert!(!session.doc.contains("sk-inline"), "{}", session.doc);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.search.api_key_env.as_deref(), Some("EXA_API_KEY"));
        assert!(cfg.search.api_key.is_none());
    }

    /// The regression test for the *mechanism*, where the test above is the one
    /// for the instance: serde ignores what it does not know, so any field the
    /// window sends that this struct lacks vanishes with a clean-looking reply.
    ///
    /// Asserts on `{e:#}` — the whole anyhow chain — not `{e}`. The outer
    /// context is only "parsing the op arguments"; the field name serde
    /// reported is one link down, and `{e}` alone would let this test pass over
    /// a refusal that never named the offender.
    #[test]
    fn set_search_refuses_an_unknown_field() {
        let err = format!(
            "{:#}",
            apply(
                "set-search",
                &starter_session("search-unknown"),
                r#"{"api_key_env":"EXA_API_KEY","bogus":1}"#,
            )
            .unwrap_err()
        );
        assert!(err.contains("bogus"), "unexpected: {err}");
    }

    /// The window's Add path, as a property of the op rather than of the panel:
    /// with no `[search]` block, `set-search {}` used to fall through every
    /// `if let Some` arm, change nothing and report success — so Add looked like
    /// it worked and the panel stayed "Off". The op refuses instead, and the
    /// refusal leaves the document byte-identical.
    #[test]
    fn set_search_with_no_fields_is_refused_not_a_silent_no_op() {
        let session = skeleton_session("search-empty");
        assert!(!session.doc.contains("[search]"));

        let reply = apply("set-search", &session, "{}").unwrap();
        assert!(
            reply
                .error
                .as_deref()
                .unwrap_or("")
                .contains("at least one"),
            "expected the empty-argument refusal, got {:?}",
            reply.error
        );
        assert_eq!(
            reply.session.unwrap().doc,
            session.doc,
            "a refusal changed the document"
        );
    }

    /// The other half: naming an engine *does* create the block, which is what
    /// the window's Add sends. `searxng`, because it is the keyless one — the
    /// schema default `exa` with no key is a block that exists and cannot run, so
    /// `from_config` returns `None` and server tools are stripped. Asserted on
    /// `from_config`, not on the text: a block that exists but does not run is
    /// exactly the failure the view now reports (`running: false`) rather than
    /// hiding, and Add should still produce a block that does run.
    #[test]
    fn set_search_naming_an_engine_creates_a_working_table() {
        let mut session = skeleton_session("search-create");
        // A valid config that simply has no `[search]` block: the skeleton itself
        // fails `validate` (a provider-less config), and this reloads through it.
        session.doc = "[server]\nlisten = \"127.0.0.1:8710\"\n\n\
                       [providers.zen]\nspec = \"anthropic\"\nbase_url = \"https://x\"\n"
            .to_string();

        let session = chain(&session, &[("set-search", r#"{"provider":"searxng"}"#)]);
        assert!(session.doc.contains("[search]"), "{}", session.doc);

        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.search.provider, "searxng");
        assert!(
            crate::search::SearchManager::from_config(&cfg.search).is_some(),
            "the block the Add button writes must actually turn search on"
        );
    }

    /// Removing `[search]` drops the table, and the doc still validates — the
    /// point being that no server tool had a reference to strand.
    #[test]
    fn remove_search_drops_the_table_and_leaves_a_valid_config() {
        let session = chain(
            &starter_session("remove-search"),
            &[(
                "set-search",
                r#"{"provider":"exa","api_key_env":"EXA_API_KEY"}"#,
            )],
        );
        assert!(session.doc.contains("[search]"));

        let session = chain(&session, &[("remove-search", "{}")]);
        assert!(!session.doc.contains("[search]"), "{}", session.doc);
        crate::config::load_from_str(&session.doc).expect("the result should still validate");
    }

    /// A document with no `[search]` has nothing to remove, and the refusal must
    /// leave the session untouched — the same shape as an unknown route id.
    #[test]
    fn remove_search_is_refused_when_there_is_no_table() {
        let session = skeleton_session("remove-search-absent");
        assert!(!session.doc.contains("[search]"));

        let reply = apply("remove-search", &session, "{}").unwrap();
        assert!(
            reply.error.as_deref().unwrap_or("").contains("[search]"),
            "expected the absent-table refusal, got {:?}",
            reply.error
        );
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    #[test]
    fn set_safeguards_review_route_lands_in_the_document() {
        let session = chain(
            &starter_session("safeguards-route"),
            &[("set-safeguards", r#"{"review_route":"claude-sonnet-5"}"#)],
        );
        assert!(session.doc.contains("[safeguards]"), "{}", session.doc);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(
            cfg.safeguards.review_route.as_deref(),
            Some("claude-sonnet-5")
        );
        assert_eq!(cfg.safeguards.timeout_secs, 30);
    }

    #[test]
    fn set_safeguards_timeout_lands_as_a_number() {
        let session = chain(
            &starter_session("safeguards-timeout"),
            &[("set-safeguards", r#"{"timeout_secs":12}"#)],
        );
        assert!(session.doc.contains("timeout_secs = 12"), "{}", session.doc);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.safeguards.timeout_secs, 12);
    }

    #[test]
    fn set_safeguards_clear_removes_the_key_and_keeps_the_comment() {
        let mut session = starter_session("safeguards-clear");
        session.doc = "[server]\nlisten = \"127.0.0.1:8710\"\n\n\
                       [providers.zen]\nspec = \"anthropic\"\nbase_url = \"https://x\"\n\n\
                       [safeguards]\n# which route\nreview_route = \"claude-sonnet-5\"\n\
                       timeout_secs = 12\n"
            .to_string();

        let session = chain(
            &session,
            &[("set-safeguards", r#"{"clear_review_route":true}"#)],
        );
        assert!(!session.doc.contains("review_route"), "{}", session.doc);
        assert!(session.doc.contains("# which route"), "{}", session.doc);
        let cfg = crate::config::load_from_str(&session.doc).unwrap();
        assert_eq!(cfg.safeguards.review_route, None);
        assert_eq!(cfg.safeguards.timeout_secs, 12);
    }

    #[test]
    fn set_safeguards_refuses_an_unknown_field() {
        let err = format!(
            "{:#}",
            apply(
                "set-safeguards",
                &starter_session("safeguards-unknown"),
                r#"{"review_route":"claude-sonnet-5","bogus":1}"#,
            )
            .unwrap_err()
        );
        assert!(err.contains("bogus"), "unexpected: {err}");
    }

    #[test]
    fn set_safeguards_refuses_a_blank_review_route() {
        let session = starter_session("safeguards-blank");
        let reply = apply("set-safeguards", &session, r#"{"review_route":"  "}"#).unwrap();
        assert!(
            reply
                .error
                .as_deref()
                .unwrap_or("")
                .contains("review_route must not be empty"),
            "expected the blank-route refusal, got {:?}",
            reply.error
        );
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    #[test]
    fn set_safeguards_with_no_fields_is_refused_not_a_silent_no_op() {
        let session = starter_session("safeguards-empty");
        let reply = apply("set-safeguards", &session, "{}").unwrap();
        assert!(
            reply
                .error
                .as_deref()
                .unwrap_or("")
                .contains("at least one"),
            "expected the empty-argument refusal, got {:?}",
            reply.error
        );
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    #[test]
    fn remove_safeguards_drops_the_table_and_leaves_a_valid_config() {
        let session = chain(
            &starter_session("remove-safeguards"),
            &[("set-safeguards", r#"{"review_route":"claude-sonnet-5"}"#)],
        );
        assert!(session.doc.contains("[safeguards]"));

        let session = chain(&session, &[("remove-safeguards", "{}")]);
        assert!(!session.doc.contains("[safeguards]"), "{}", session.doc);
        crate::config::load_from_str(&session.doc).expect("the result should still validate");
    }

    #[test]
    fn remove_safeguards_is_refused_when_there_is_no_table() {
        let session = skeleton_session("remove-safeguards-absent");
        assert!(!session.doc.contains("[safeguards]"));

        let reply = apply("remove-safeguards", &session, "{}").unwrap();
        assert!(
            reply
                .error
                .as_deref()
                .unwrap_or("")
                .contains("[safeguards]"),
            "expected the absent-table refusal, got {:?}",
            reply.error
        );
        assert_eq!(reply.session.unwrap().doc, session.doc);
    }

    #[test]
    fn view_reports_safeguards_from_the_session_document() {
        let session = starter_session("view-safeguards");
        assert!(view(&session).unwrap().safeguards.is_none());

        let session = chain(
            &session,
            &[(
                "set-safeguards",
                r#"{"review_route":"claude-sonnet-5","timeout_secs":12}"#,
            )],
        );
        let s = view(&session)
            .unwrap()
            .safeguards
            .expect("a present table is reported");
        assert_eq!(s.review_route.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(s.timeout_secs, 12);
    }

    /// The chain the plan promised: `set-search {api_key_env}` followed by
    /// `remove-search` leaves **one** delete for `search.<provider>`, not two —
    /// which is `stage_delete`'s `any()` guard doing its job.
    ///
    /// The slot is read off the *document*, `search.exa` from the provider
    /// `set-search` just wrote — not the default. A `remove-search` that read the
    /// table after removing it would stage `search.searxng` here, the default
    /// provider, and this assertion is what pins the read ordering.
    #[test]
    fn remove_search_stages_the_document_provider_slot() {
        let session = chain(
            &starter_session("search-slot"),
            &[(
                "set-search",
                r#"{"provider":"exa","api_key_env":"EXA_API_KEY"}"#,
            )],
        );
        let session = chain(&session, &[("remove-search", "{}")]);
        assert_eq!(session.plan.deletes, vec!["search.exa".to_string()]);
        assert!(session.plan.deletes.len() == 1, "a delete was staged twice");
    }

    /// A refusal stages nothing: the provider read happens before the removal so
    /// the slot is right, but it must only be *used* on the success branch.
    #[test]
    fn refused_remove_search_stages_no_delete() {
        let session = skeleton_session("search-refused");
        assert!(!session.doc.contains("[search]"));
        let reply = apply("remove-search", &session, "{}").unwrap();
        assert!(reply.error.is_some());
        assert!(reply.session.unwrap().plan.deletes.is_empty());
    }

    /// The whole point of `--view`: a document that has never been on disk still
    /// renders. The starter skeleton is a validation *failure* (`config::validate`
    /// rejects a provider-less config), so a `view()` that went through
    /// `load_from_str` would fail here — and the first-run window would be blank,
    /// which is the bug this mode exists to fix.
    #[test]
    fn view_renders_the_skeleton_that_validation_rejects() {
        let session = skeleton_session("view-fresh");
        assert!(
            validation(&session).is_some(),
            "the skeleton is supposed to be invalid; the test rests on that"
        );

        let view = view(&session).expect("the skeleton must still render");
        assert!(view.providers.is_empty());
        assert!(view.routes.is_empty());
        assert!(view.search.is_none());
        assert_eq!(view.config_path, session.path);
    }

    /// The read path is the redaction boundary: a view carries key *tiers* and
    /// header *names*, so a document full of secrets must render without one
    /// appearing in the JSON the window receives.
    ///
    /// The document is built here rather than taken from `Doc::fixture` because
    /// the fixture declares no `extra_headers` — and the header name is half of
    /// what this asserts, so a fixture without one would leave the redaction
    /// claim untested while looking like it passed.
    #[test]
    fn view_carries_no_key_value() {
        let path = temp_path("view-redaction");
        let session = Session {
            doc: "[server]\nlisten = \"127.0.0.1:8710\"\n\n\
                  [providers.zen-go]\nspec = \"openai\"\n\
                  base_url = \"https://opencode.ai/zen/go\"\napi_key = \"or-key\"\n\n\
                  [providers.zen-go.extra_headers]\n\
                  \"x-opencode-session\" = \"session-token\"\n"
                .to_string(),
            plan: PlanRepr::default(),
            path: path.display().to_string(),
        };

        let rendered = view(&session).unwrap();
        let json = serde_json::to_string(&rendered).unwrap();

        assert!(!json.contains("or-key"), "an inline key leaked: {json}");
        assert!(
            !json.contains("session-token"),
            "a header value leaked: {json}"
        );
        // ...and the name *is* reported, by construction: `view::provider_view`
        // reads `extra_headers.keys()`, so a name that survived means the value
        // did too. Without this line a `view()` that dropped the table entirely
        // would pass both redaction assertions.
        assert!(
            json.contains("x-opencode-session"),
            "the header *name* should be reported: {json}"
        );
        assert_eq!(
            rendered.providers[0].extra_header_names,
            vec!["x-opencode-session".to_string()]
        );
    }

    /// The in-process half of the store tier: with the store root pointed at a
    /// directory that has never been written, a provider whose only key source is
    /// the store reports `missing` with the run-`setup` note — which is what a
    /// first run looks like, and the state the window must not present as an
    /// error.
    ///
    /// The *other* half — a key the store does hold reporting the store tier — is
    /// not testable from here. `view()` opens the store itself: `secrets::open`
    /// derives its root from `$TURNPIKE_HOME` and its namespace from the config
    /// path, so a store this test built in memory would never be the store the
    /// lookup reads. That half needs a child process with its own `TURNPIKE_HOME`,
    /// and lives in `tests/config_edit_stdout.rs`:
    /// `view_reports_a_key_the_store_holds`.
    #[test]
    fn view_reports_a_missing_key_as_missing() {
        let path = temp_path("view-missing-key");
        let session = Session {
            doc: "[server]\nlisten = \"127.0.0.1:8710\"\n\n[providers.zen]\n\
                  spec = \"anthropic\"\nbase_url = \"https://opencode.ai/zen\"\n"
                .to_string(),
            plan: PlanRepr::default(),
            path: path.display().to_string(),
        };

        let rendered = view(&session).unwrap();
        assert_eq!(rendered.providers.len(), 1);
        assert!(
            rendered.providers[0].key.missing,
            "a key with no source reported as present: {:?}",
            rendered.providers[0].key
        );
        assert_eq!(rendered.providers[0].key.tier, "missing");
    }

    /// `Reply` grew a third field for `--view`, and the other modes must not have
    /// grown it alongside: the desktop shell parses these and a stray `view` on
    /// every op would be bytes nothing asked for.
    #[test]
    fn the_view_field_appears_only_when_asked_for() {
        let session = starter_session("reply-view-field");

        let plain = serde_json::to_value(Reply::ok(clone_session(&session))).unwrap();
        assert!(plain.get("view").is_none(), "{plain}");
        assert!(
            serde_json::to_value(Reply::refused(clone_session(&session), "no"))
                .unwrap()
                .get("view")
                .is_none()
        );

        let with = serde_json::to_value(
            Reply::ok(clone_session(&session)).with_view(view(&session).unwrap()),
        )
        .unwrap();
        // By id, not by index: `providers` is a `BTreeMap`, so the fixture
        // renders `openrouter` first and an index-based assertion would be
        // pinning alphabetical order rather than the mapping.
        let ids: Vec<&str> = with["view"]["providers"]
            .as_array()
            .expect("providers is an array")
            .iter()
            .map(|p| p["id"].as_str().expect("every provider has an id"))
            .collect();
        assert!(ids.contains(&"zen"), "zen is missing from {ids:?}");
        assert_eq!(
            ids.len(),
            3,
            "the whole provider list should render: {ids:?}"
        );
        // The session is still whole beside it — `with_view` attaches, it does
        // not replace.
        assert_eq!(with["session"]["path"], session.path);
    }

    #[test]
    fn validation_reports_the_same_verdict_as_the_commit_gate() {
        let mut session = starter_session("validation");
        assert!(
            validation(&session).is_none(),
            "the starter should validate"
        );

        // No providers at all is what `config::validate` rejects.
        session.doc = "[server]\nlisten = \"127.0.0.1:8710\"\n\n[providers]\n".to_string();
        let reason = validation(&session).expect("an empty provider table should not validate");
        assert!(
            reason.contains("not valid") || reason.contains("provider"),
            "{reason}"
        );
    }

    #[test]
    fn save_refuses_a_document_the_gate_rejects() {
        let path = temp_path("save-invalid");
        let session = Session {
            doc: "[server]\nlisten = \"127.0.0.1:8710\"\n\n[providers]\n".to_string(),
            plan: PlanRepr::default(),
            path: path.display().to_string(),
        };
        let err = save(&session).unwrap_err();
        assert!(format!("{err:#}").contains("not valid"), "{err:#}");
        assert!(!path.exists(), "an invalid document was written");
    }

    #[test]
    fn a_saved_session_leaves_comments_intact() {
        let path = temp_path("comments");
        let body = "# top of file\n# second line\n\n[server]\n\
                    # the listen line\nlisten = \"127.0.0.1:8710\"\n";
        std::fs::write(&path, body).unwrap();

        let session = load(Some(path.clone())).unwrap();
        let session = chain(
            &session,
            &[(
                "add-provider",
                r#"{"id":"zen2","spec":"anthropic","base_url":"https://example.test"}"#,
            )],
        );
        let doc = Doc::parse(&session.doc).unwrap();
        let mut store = memory_store();
        commit_doc(&doc, &session.plan.to_plan(), &path, &mut store, false).unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        for comment in ["# top of file", "# second line", "# the listen line"] {
            assert!(written.contains(comment), "dropped {comment:?}:\n{written}");
        }
    }
}
