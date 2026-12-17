// Mirrors `desktop/src-tauri/src/supervisor.rs::Status`. Field names stay
// snake_case, matching `config.toml` and `turnpike config --json`.
export type Status =
  | { state: "stopped" }
  | { state: "starting" }
  | { state: "stopping" }
  | { state: "running"; listen: string; routes: number }
  | { state: "crashed"; code: number | null; restarts: number; in_ms: number }
  | { state: "failed"; reason: string };

/// The five configuration sections the Settings shell can show. `Logs` is not
/// one of them: it is a view of the running gateway, not of the config document.
export type SettingsSection = "Overview" | "Providers" | "Search" | "Routes" | "Doctor";

/// Mirrors `desktop/src-tauri/src/settings.rs`. Every value here comes from
/// `turnpike config --json`, which reports a key's *tier* and never its value.
export interface KeyView {
  tier: string;
  missing: boolean;
  note?: string;
}

export interface ProviderView {
  id: string;
  spec: string;
  base_url: string;
  api_key_env: string | null;
  /** Header *names* only — some of these values are session tokens. */
  extra_header_names: string[];
  key: KeyView;
}

export interface TargetView {
  provider: string;
  model: string;
  display_name: string | null;
  context_tokens: number | null;
  /** UTC windows in which this target is pricey, `HH:MM-HH:MM`. Empty = always available. */
  peak_hours: string[];
  /** Weekdays on which those windows apply, `mon`..`sun`. All seven = every day. Optional so a view from an older supervised CLI (which predates the key) still type-checks; absent means all seven. */
  peak_days?: string[];
  /** Whether this target may serve. A disabled pair stays listed so it can be re-enabled. */
  enabled: boolean;
  spec: string | null;
}

/** One model id a provider advertises, as `provider_models` returns it. */
export interface RemoteModel {
  id: string;
  display_name: string | null;
}

export interface RouteView {
  id: string;
  strategy: string;
  cache_affinity: boolean;
  /** Peak windows reorder this route's targets for any strategy. */
  respect_peak_hours: boolean;
  display_name: string | null;
  context_tokens: number | null;
  targets: TargetView[];
}

export interface SearchView {
  provider: string;
  max_loops: number;
  base_url: string | null;
  /// Whether the gateway would build a search manager from this block. `false`
  /// on a block that exists and cannot run — an `exa` engine with no resolvable
  /// key — which renders as "not running", never as absent: the key editor is
  /// the only way out of that state.
  running: boolean;
  key: KeyView;
}

/**
 * Mirrors `view.rs::SafeguardsView` — the `[safeguards]` block the Routes panel's
 * Auto mode checks card edits. `review_route` is the stored route id verbatim,
 * so a stale one stays visible and fixable. `null` means the key is absent (off).
 */
export interface SafeguardsView {
  review_route: string | null;
  timeout_secs: number;
}

export interface ConfigView {
  config_path: string;
  listen: string;
  providers: ProviderView[];
  routes: RouteView[];
  search: SearchView | null;
  /**
   * `null` (or absent on a view from an older supervised CLI) means the document
   * has no `[safeguards]` table. Optional for that older-CLI reason.
   */
  safeguards?: SafeguardsView | null;
}

export type SettingsPayload =
  | { kind: "view"; view: ConfigView }
  | { kind: "error"; message: string };

/// Mirrors `desktop/src-tauri/src/config_edit.rs::SessionPayload`.
///
/// `id` addresses the staged session living in the app's Rust side. `staged_keys`
/// is a list of *slots*, never values: a pasted key's plaintext stays on the Rust
/// side for the life of the session and has no command that returns it.
export interface SessionPayload {
  id: string;
  /// `SettingsPayload`, not `ConfigView`: the view is rendered from the
  /// session's own *document*, which on a fresh setup has never been written —
  /// so a first run is an ordinary `view` of the starter skeleton, never an
  /// error about a config path that does not exist yet.
  view: SettingsPayload;
  /// Whether the session's file is absent — the first-run state. It is the Rust
  /// side's answer, read off the filesystem, because the window cannot tell
  /// "nothing configured yet" from "nothing on disk yet" through a redacted
  /// view. False once a save has created the file.
  fresh: boolean;
  /** Plan slots a key is staged for (`provider.zen`). Never values. */
  staged_keys: KeySlot[];
  error?: string;
}

/// Mirrors `SaveOutcome`. `refused` is the CLI declining — a strategy on a
/// one-target route, or removing a provider a route still references — which
/// leaves the file on disk untouched.
///
/// `saved` carries the whole session payload, not just the view: the session
/// stays open across a save, so the window keeps its id and its staged slots.
export type SaveOutcome =
  | { kind: "saved"; session: SessionPayload }
  | { kind: "refused"; message: string }
  | { kind: "error"; message: string };

/// Mirrors `config_edit.rs::CheckView`, which mirrors `doctor.rs::Check`.
export interface CheckView {
  id: string;
  status: "ok" | "warn" | "fail" | "skip";
  summary: string;
  detail?: string;
  fix?: string;
}

/// The plan key a staged secret lives under: `provider.<id>` or
/// `search.<provider>` — the search slot is keyed by provider, so exa's key is
/// never reused for searxng.
export type KeySlot = string;

export interface LogLine {
  stream: "stdout" | "stderr";
  line: string;
}

/// Mirrors `desktop/src-tauri/src/cli_install.rs::CliStatus`.
///
/// `version` is null when `turnpike --version` gave no answer — an unreadable
/// version is not evidence of a wrong one, so that stays `ready`.
export type CliStatus =
  | { state: "ready"; path: string; version: string | null }
  | {
      state: "versionMismatch";
      path: string;
      found: string;
      expected: string;
      payload: string | null;
    }
  | { state: "missing"; payload: string }
  | { state: "unavailable"; reason: string };

/// Mirrors `cli_install.rs::Installed`: the status after an install, plus any
/// advice the user still needs (on unix, whether to add the install dir to PATH).
export interface Installed {
  status: CliStatus;
  note: string | null;
}

/// Mirrors `desktop/src-tauri/src/update.rs::UpdateStatus`.
///
/// `notes` is the release body, which a release may not carry.
export type UpdateStatus =
  | { state: "checking" }
  | { state: "current"; version: string }
  | {
      state: "available";
      version: string;
      current: string;
      notes: string | null;
    }
  | { state: "downloading"; version: string }
  | { state: "installing"; version: string }
  | { state: "failed"; reason: string };
