<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { get } from "svelte/store";
  import * as api from "../lib/api";
  import { cli } from "../lib/stores";
  import type {
    CheckView,
    ConfigView,
    ProviderView,
    SessionPayload,
    SettingsPayload,
    SettingsSection,
  } from "../lib/types";
  import Icon from "../lib/Icon.svelte";
  import Nav from "../lib/Nav.svelte";
  import Doctor from "./config/Doctor.svelte";
  import Providers from "./config/Providers.svelte";
  import Routes from "./config/Routes.svelte";
  import Safeguards from "./config/Safeguards.svelte";
  import Search from "./config/Search.svelte";

  /// The five sections, in the order they render.
  ///
  /// A *tab* list, distinct from `PANELS` below, and the difference is
  /// deliberate. `Overview` is a landing page that owns no edit, and `Doctor` is
  /// read-only — neither can ever be `touched`, so putting them in the
  /// attribution set would give the bar's sentence a name it can never honestly
  /// print. The tabs are what the user navigates; the panels are what the
  /// session can be dirty in.
  const TABS: readonly SettingsSection[] = [
    "Overview",
    "Providers",
    "Search",
    "Routes",
    "Doctor",
  ];
  type SubTab = SettingsSection;

  /// The three panels that can hold an edit, in the order they appear on
  /// screen. The heading markers and the bar's sentence both read this list, so
  /// the two cannot disagree about spelling or order.
  const PANELS = ["Providers", "Search", "Routes"] as const;
  type Panel = (typeof PANELS)[number];

  /// The rail's decorative icons, one per section, so the item list is built
  /// from `TABS` rather than spelling the names a second time.
  const ICONS: Record<SubTab, string> = {
    Overview: "home",
    Providers: "server",
    Search: "globe",
    Routes: "route",
    Doctor: "pulse",
  };
  const NAV_ITEMS = TABS.map((t) => ({ id: t, label: t, icon: ICONS[t] }));

  /// `section` is how `App` drives this pane from the app's single rail; when
  /// the pane is mounted on its own (as its tests do), it owns its tab instead.
  /// `onDirty` / `onDoctorCount` report upward so the app rail can carry the
  /// unsaved dot and Doctor's count while the pane is showing.
  let {
    section = "Overview",
    showNav = true,
    onDirty,
    onDoctorCount,
  }: {
    section?: SubTab;
    showNav?: boolean;
    onDirty?: (panels: Panel[]) => void;
    onDoctorCount?: (n: number) => void;
  } = $props();

  /// Which section is showing. In embedded mode it follows `section`; standalone
  /// nothing changes that prop, so the effect runs once and this is free to own
  /// the selection.
  let tab = $state<SubTab>("Overview");

  $effect(() => {
    tab = section;
  });

  /// The staged session, and everything the window knows about it.
  ///
  /// `session` is the opaque id the Rust side holds; the *document* never comes
  /// back here — only the redacted view of it, which is what lets the window
  /// render a config without ever seeing a key. `dirty` is set by any edit and
  /// cleared by Save or Discard; it is what makes "discard changes" honest,
  /// since nothing reached the disk in between.
  let session = $state<string | null>(null);
  let payload = $state<SettingsPayload | null>(null);
  let checks = $state<CheckView[]>([]);
  let dirty = $state(false);
  /// Which panels are holding an edit, so the window can say *where* rather than
  /// only *that*. A panel, never a row or a field: one op can touch several
  /// document keys (`set-provider-key-env` writes `api_key_env` *and* strips an
  /// inline key) and the redacted view cannot see a key *value* change at all, so
  /// anything finer would be a guess. The op's own name is the level at which the
  /// claim is true.
  let touched = $state<Panel[]>([]);
  let busy = $state(false);
  /// The slots a key is staged for, never values. Kept beside `payload` rather
  /// than derived from it: `staged_keys` is a sibling of `view` on the session
  /// payload, and flattening the two here is what makes the badge render.
  let stagedKeys = $state<string[]>([]);
  /// The last refusal or failure, in the CLI's own words.
  let problem = $state<string | null>(null);
  /// The answer to the last explicit Validate — `null` for "not asked yet, or
  /// it would pass", a string for the write gate's own refusal.
  ///
  /// Distinct from `problem`, which is a *failure*: an edit the CLI refused, or
  /// a command that would not run. This is neither — it is the answer to a
  /// question the user asked on purpose, and it is about the staged document as
  /// a whole, the same question Save asks. `checked` is what keeps `null`
  /// meaning both "would pass" and "never asked" from rendering the same thing:
  /// the verdict line only appears once the user has actually asked.
  let verdict = $state<string | null>(null);
  let checked = $state(false);

  /// The config path, for the Doctor panel's "on disk" line and the fresh-setup
  /// copy. Known before a session exists, which is exactly when it is needed.
  let configPath = $state("");

  /// Whether this session's file does not exist yet — the first-run case.
  ///
  /// It comes from the *session* payload, never from `settingsConfigPath` or a
  /// filesystem check here: only the Rust side knows whether `config-edit`
  /// seeded from a file or from the in-memory skeleton, and a window that
  /// guessed would either offer to create a file that already exists or hide
  /// the walkthrough from someone who needs it.
  let freshSetup = $state(false);

  onMount(load);

  const view = (p: SettingsPayload | null): ConfigView | null =>
    p && p.kind === "view" ? p.view : null;

  const v = $derived(view(payload));

  /// The walkthrough's own picture of the document, read off the seeded
  /// session even though it is not on disk. Empty means "nothing to serve yet".
  const freshProviders = $derived(v?.providers.length ?? 0);
  const freshRoutes = $derived(v?.routes.length ?? 0);

  /// Which step the walkthrough is pointing at. Three, in the order the config
  /// layer demands them: a provider (nothing resolves without one), a route
  /// pointing at it, then Save — which is also the only moment a key is
  /// committed.
  type Step = { n: number; title: string; done: boolean; body: string };
  const steps = $derived.by((): Step[] => {
    const haveProvider = freshProviders > 0;
    const haveRoute = freshRoutes > 0;
    return [
      {
        n: 1,
        title: "Add a provider",
        done: haveProvider,
        body: "An upstream to send requests to. You need its base URL and the wire format it speaks (anthropic or openai).",
      },
      {
        n: 2,
        title: "Point a route at it",
        done: haveRoute,
        body: "A route is the model name your client asks for. It maps onto one of the providers above, and remaps it to the upstream model id.",
      },
      {
        n: 3,
        title: "Give it a key, then save",
        done: false,
        body: "Name the environment variable holding the key, or paste the value to store it encrypted. Nothing is written until you save.",
      },
    ];
  });

  /// The panels holding an edit, in `PANELS` order and deduped.
  ///
  /// Derived from the set, not from arrival order: three provider edits then a
  /// route edit must read `Providers, Routes`, not `Routes, Providers`.
  const touchedList = $derived(PANELS.filter((p) => touched.includes(p)));

  /// The bar's first sentence. Naming the panels is the whole point: `dirty` and
  /// `touched` are set on the same success path and cleared by the same
  /// `reloaded()`, so a dirty session always has at least one panel to name and
  /// there is no bare-sentence case to fall back to — `mark` is what makes the
  /// sentence specific, and nothing can set `dirty` without it.
  const status = $derived(
    !dirty
      ? "No unsaved changes."
      : `Unsaved changes in ${touchedList.join(", ")}.`,
  );

  /// Remember that a panel is holding an edit.
  ///
  /// Append-only: nothing unmarks here, because the only thing that clears a
  /// marker is a reload — see `reloaded()`.
  function mark(panel: Panel) {
    if (!touched.includes(panel)) touched = [...touched, panel];
  }

  /// Every path that re-seeds the session from the file — load, save, discard —
  /// lands here. A marker surviving a document that was just re-read would be a
  /// claim about an edit that no longer exists.
  function reloaded() {
    dirty = false;
    touched = [];
    // A verdict describes a staged document. After a reload the document is the
    // file again, so a verdict asked about the edits that were just thrown away
    // would be the one wrong answer — and a reassuring one.
    verdict = null;
    checked = false;
  }

  /// Which panel a staged slot belongs to. The slot names it: `provider.zen` is
  /// Providers, and anything under `search.` is Search — `search.<provider>`, so
  /// a `startsWith("provider")` test would file Search's keys under Providers,
  /// the one panel that can never resolve them.
  const panelForSlot = (slot: string): Panel =>
    slot.startsWith("search.") ? "Search" : "Providers";

  /// Findings worth a marker on the Doctor tab: the same `notable` filter the
  /// Doctor panel itself uses, so the count on the tab button and the rows in
  /// the panel cannot disagree.
  const doctorCount = $derived(
    checks.filter((c) => c.status === "fail" || c.status === "warn").length,
  );

  /// Keep the app rail's markers in step with this pane. No-op when the pane is
  /// mounted on its own, which is why both hooks are optional.
  ///
  /// The callbacks are read through `untrack`: a parent that passes a fresh
  /// closure on every render would otherwise make the callback identity an
  /// effect dependency, so setting the parent state it writes would re-run the
  /// effect and loop. Only the reported value is tracked.
  $effect(() => {
    const panels = touchedList;
    untrack(() => onDirty?.(panels));
  });
  $effect(() => {
    const n = doctorCount;
    untrack(() => onDoctorCount?.(n));
  });

  /// One place the whole session payload lands, so `view` and `staged_keys`
  /// cannot be updated out of step with each other.
  function take(next: SessionPayload) {
    session = next.id;
    payload = next.view;
    freshSetup = next.fresh ?? false;
    stagedKeys = next.staged_keys ?? [];
    if (next.error) problem = next.error;
    // A verdict describes the document that was staged when it was asked for.
    // Every edit installs a new one through here, so a check surviving an edit
    // would be an answer about a document that no longer exists — and it would
    // read as the current one. Clearing it here covers load, save, discard and
    // every op at once, because they all land in this one function.
    verdict = null;
    checked = false;
  }

  async function load() {
    busy = true;
    problem = null;
    try {
      configPath = await api.settingsConfigPath();
      // A session is seeded from the file when there is one and from the
      // starter text when there is not — the fresh-setup path. Either way it
      // writes nothing, so opening the tab is free.
      const next = await api.configEditLoad();
      take(next);
      await refreshDoctor();
    } catch (e) {
      payload = { kind: "error", message: String(e) };
    } finally {
      reloaded();
      busy = false;
    }
  }

  /// Doctor is advisory and read-only; a failure here is an empty list, never a
  /// broken window.
  async function refreshDoctor() {
    if (!configPath) return;
    try {
      checks = await api.doctorView(configPath);
    } catch {
      checks = [];
    }
  }

  /// The ops that write a route's `target` chain. Their `index` argument is a
  /// **chain** index — the `target` array index including 0 — and that meaning
  /// arrived with the array-only shape. An older supervised CLI reads the same
  /// argument relative to an array that *excluded* target 0, so a
  /// `remove-target` would act on a different upstream than the user pointed
  /// at, and an `add-target`'s `peak_hours` would be silently dropped. The app
  /// already detects that version skew and offers a Reinstall; `apply` refuses
  /// these rather than letting one land somewhere the user did not mean.
  const CHAIN_OPS = new Set([
    "add-target",
    "remove-target",
    "move-target",
    "set-target",
    "set-target-enabled",
    "set-peak-hours",
  ]);

  /// Every edit goes through here: one op, the whole new session back.
  ///
  /// A refusal arrives as a **resolved** payload with `error` set and the
  /// session unchanged — a process-level failure is what throws — so this
  /// returns whether the document actually changed. `dirty` and `mark` are only
  /// reached on the success path, and the panels key their draft-clearing on the
  /// return value rather than on the `await` finishing: awaiting a refusal looks
  /// exactly like awaiting a success, which is best illustrated by a write-only
  /// token like an extra-header value, silently discarded if the panel treated
  /// the two as one.
  ///
  /// `panel` is the panel the op belongs to, which is the finest claim this side
  /// can honestly make: one op may touch several document keys (`set-provider-
  /// key-env` writes `api_key_env` *and* strips an inline key) and the view it
  /// gets back is redacted, so a per-row attribution would be a guess.
  async function apply(
    op: string,
    args: Record<string, unknown>,
    panel: Panel,
  ): Promise<boolean> {
    if (!session) return false;
    // See `CHAIN_OPS`: a known version mismatch means the binary's index
    // semantics are not this window's, and there is no way to translate between
    // them. An *unknown* version stays `ready`, so this only fires on skew the
    // app is sure about.
    if (CHAIN_OPS.has(op)) {
      const s = get(cli);
      if (s?.state === "versionMismatch") {
        problem = `The turnpike CLI here is ${s.found}, but this app needs ${s.expected} — reinstall it before editing a route's targets.`;
        return false;
      }
    }
    busy = true;
    problem = null;
    try {
      const next = await api.configEditApply(session, op, args);
      // `take` installs the returned document and surfaces `next.error`, so the
      // refusal reads in the wizard's own words and nothing else here has to
      // know how a refusal is shaped.
      take(next);
      if (next.error) return false;
      dirty = true;
      mark(panel);
      return true;
    } catch (e) {
      problem = String(e);
      return false;
    } finally {
      busy = false;
    }
  }

  /// Keys go to the *plan*, not the document, and the ops that touch the plan
  /// have nothing to refuse — so this mirror of `apply` returns nothing. The
  /// panels await it only to keep typing disabled while it runs.
  async function stageKey(slot: string, value: string) {
    if (!session) return;
    busy = true;
    problem = null;
    try {
      const next = await api.configEditStageKey(session, slot, value);
      take(next);
      if (next.error) return;
      dirty = true;
      mark(panelForSlot(slot));
    } catch (e) {
      problem = String(e);
    } finally {
      busy = false;
    }
  }

  async function unstageKey(slot: string) {
    if (!session) return;
    busy = true;
    problem = null;
    try {
      const next = await api.configEditUnstageKey(session, slot);
      take(next);
    } catch (e) {
      problem = String(e);
    } finally {
      busy = false;
    }
  }

  async function save() {
    if (!session) return;
    busy = true;
    problem = null;
    try {
      const outcome = await api.configEditSave(session);
      if (outcome.kind === "saved") {
        take(outcome.session);
        reloaded();
        await refreshDoctor();
      } else {
        // `refused` and `error` read the same to the user: the CLI said no and
        // nothing was written. The message for a refusal is the wizard's own.
        problem = outcome.message;
      }
    } catch (e) {
      problem = String(e);
    } finally {
      busy = false;
    }
  }

  /// Ask the write gate the question Save will ask, of the document as it is
  /// staged right now.
  ///
  /// Deliberately not `doctorView`: Doctor reads the **file on disk**, so on a
  /// first run it would report on a file that does not exist, and after an edit
  /// it would report on the version the user is about to replace. This is the
  /// only check that can see what Save would actually write.
  ///
  /// A refusal is an *answer*, not a failure — the CLI exits 0 having said why —
  /// so it lands in `verdict`, beside the session it describes, rather than in
  /// `problem` above it. A session that is gone or a CLI that would not run is
  /// neither, and does go to `problem`: no verdict is not a verdict of invalid.
  async function validate() {
    if (!session) return;
    busy = true;
    problem = null;
    try {
      verdict = await api.configEditValidate(session);
      checked = true;
    } catch (e) {
      problem = String(e);
      verdict = null;
      checked = false;
    } finally {
      busy = false;
    }
  }

  /// Discard is a reload: forget the staged session and seed a fresh one from
  /// the file, which is untouched.
  async function discard() {
    if (!session) return;
    const old = session;
    session = null;
    reloaded();
    problem = null;
    try {
      await api.configEditDiscard(old);
    } catch {
      // Forgetting an in-memory session cannot fail in a way worth reporting.
    }
    await load();
  }

  // --- op shims: the panels speak the CLI's argument names, nothing more ---
  //
  // Each one names its own panel, which is what the heading markers and the
  // bar's sentence read. The op table is fixed, so this mapping is total.

  const addProvider = (id: string, spec: string, baseUrl: string) =>
    apply("add-provider", { id, spec, base_url: baseUrl }, "Providers");

  const removeProvider = (id: string) =>
    apply("remove-provider", { id }, "Providers");

  /// Naming an env var also strips any inline key, in the one edit the CLI has.
  const setKeyEnv = (id: string, envVar: string) =>
    apply("set-provider-key-env", { id, env_var: envVar }, "Providers");

  /// One provider's `base_url`, through the same generic scalar op the wizard's
  /// own `edit_provider` uses. `SetProvider` is a generic setter, so the *shape*
  /// of this shim is what keeps the window to one field: it hardcodes the key
  /// rather than forwarding one, which is also why `Providers.svelte`'s prop is
  /// named `onSetBaseUrl` instead of a generic `onSetScalar` (`spec` travels
  /// through the same op with no validation — only `add-provider` calls
  /// `spec_from` — so a generic prop would put an unvalidated write in reach).
  const setProviderBaseUrl = (id: string, value: string) =>
    apply("set-provider", { id, key: "base_url", value }, "Providers");

  /// One `[providers.<id>.extra_headers]` entry.
  ///
  /// The write the whole of Issue 3 is about: `zen-go` rejects a request that
  /// carries no `x-opencode-session`, and until this op existed neither the
  /// wizard nor the window could write one. The value is write-only — it goes
  /// out and is never read back, the same door the staged key keeps shut.
  const setProviderHeader = (id: string, name: string, value: string) =>
    apply("set-provider-header", { id, name, value }, "Providers");

  /// `null` is the CLI's "remove this key" spelling, the same one `set-route`
  /// uses for an optional. Sent from a *separate* prop rather than folded into
  /// `setProviderHeader`, so "set an empty value" and "delete this header" can
  /// never collapse into the same call.
  const removeProviderHeader = (id: string, name: string) =>
    apply("set-provider-header", { id, name, value: null }, "Providers");

  const setRouteScalar = (id: string, key: string, value: string | null) =>
    apply("set-route", { id, key, value }, "Routes");

  const setStrategy = (id: string, strategy: string) =>
    apply("set-strategy", { id, strategy }, "Routes");

  const addTarget = (id: string, args: Record<string, unknown>) =>
    apply("add-target", { id, ...args }, "Routes");

  /// The **chain** index, which is the `target` array index: every model is a
  /// `[[routes.<id>.target]]` block, target 0 included.
  const removeTarget = (id: string, index: number) =>
    apply("remove-target", { id, index }, "Routes");

  /// Reorder the chain. Both positions are chain indexes; the block moves whole,
  /// so a comment above its header travels with it.
  const moveTarget = (id: string, from: number, to: number) =>
    apply("move-target", { id, from, to }, "Routes");

  /// One target's UTC peak windows and the weekdays they are active on.
  /// `days` all seven is the default (the CLI omits the key); an empty list
  /// means the windows never apply.
  const setPeakHours = (id: string, index: number, windows: string[], days: string[]) =>
    apply("set-peak-hours", { id, index, windows, days }, "Routes");

  /// Boolean route flags, through the generic scalar op.
  ///
  /// `set-route` takes its value as a string, and the CLI's `value_for` turns
  /// `"true"`/`"false"` into TOML booleans; `null` removes the key, which is how
  /// both flags express "off" — their schema default.
  const setRouteFlag = (id: string, key: string, enabled: boolean) =>
    apply("set-route", { id, key, value: enabled ? "true" : null }, "Routes");

  /// Sticky per conversation (engages under `load-balance` with 2+ enabled
  /// targets; `doctor`'s `routes-affinity-shape` names anywhere else).
  const setAffinity = (id: string, enabled: boolean) =>
    setRouteFlag(id, "cache_affinity", enabled);

  /// Peak awareness for **any** strategy: the targets are ordered by their own
  /// UTC windows before the strategy picks.
  const setPeakAware = (id: string, enabled: boolean) =>
    setRouteFlag(id, "respect_peak_hours", enabled);

  /// Take one chain entry in or out of service. The **chain** index, like
  /// `remove-target`; enabling removes the key (the default), disabling writes
  /// `enabled = false`.
  const setTargetEnabled = (id: string, index: number, enabled: boolean) =>
    apply("set-target-enabled", { id, index, enabled }, "Routes");

  /// The provider's advertised model ids for the picker. A failure is the
  /// picker's own note, never the panel's: the field stays free text.
  const fetchModels = (provider: string) => api.providerModels(provider);

  /// `[search]`'s document scalars — provider, base_url, max_loops, api_key_env.
  const setSearch = (args: Record<string, unknown>) =>
    apply("set-search", args, "Search");

  /// Adding `[search]` names an engine, and it names **searxng**.
  ///
  /// The schema default is exa, and exa has no key yet on a config that never had
  /// a `[search]` block — so an exa block would be created that exists and cannot
  /// run (`SearchManager::from_config` returns `None`, server tools stripped). The
  /// view renders that state rather than collapsing the panel, so the select could
  /// still move to exa and a key be named — but Add should hand the user a block
  /// that works, and naming the keyless engine is what does that.
  ///
  /// A thunk, not the bare op: `Search.svelte`'s button calls it with no
  /// arguments, and `apply`'s second parameter is the args object — passing the
  /// click event through would put a `MouseEvent` where the CLI expects JSON.
  const addSearch = () => apply("set-search", { provider: "searxng" }, "Search");

  /// Removing `[search]` takes **no args**, so it must send `{}` and never
  /// `""` — `parse_args` refuses an empty string outright. The op reads the
  /// provider off the document to stage `search.<provider>` for deletion, which
  /// is why it needs nothing from here.
  const removeSearch = () => apply("remove-search", {}, "Search");

  /// `[safeguards]` — Auto mode checks. The block is top-level in the document
  /// but lives on the Routes panel: it names a route and only matters for
  /// routes (a bridged route's provider cannot carry the Auto mode protocol).
  const setSafeguards = (args: Record<string, unknown>) =>
    apply("set-safeguards", args, "Routes");

  /// Removing `[safeguards]` takes no args — `{}` not `""`, like `remove-search`.
  /// Unlike `remove-search` there is no key slot to stage: the block owns no
  /// secret, so only the document changes.
  const removeSafeguards = () => apply("remove-safeguards", {}, "Routes");
</script>

{#if payload === null}
  <div class="panel"><div class="empty">Loading…</div></div>
{:else if payload.kind === "error"}
  <div class="panel">
    <h2>Could not read the config</h2>
    <div class="empty">
      <p>{payload.message}</p>
      <p class="sub">Looked at <code>{configPath}</code></p>
      <div class="actions"><button onclick={load}>Try again</button></div>
    </div>
  </div>
{:else if payload.kind === "view"}
  {#if freshSetup}
    <div class="panel">
      <h2>No configuration yet</h2>
      <div class="empty">
        Nothing at <code>{configPath}</code> yet. Everything below starts from the
        starter config and is written for the first time when you save.
      </div>
    </div>

    {#if v && v.providers.length === 0}
      <div class="panel">
        <h2>Getting to a working config</h2>
        <ol class="steps">
          {#each steps as s (s.n)}
            <li>
              <span class="stepn" class:done={s.done}>{s.done ? "✓" : s.n}</span>
              <div>
                <b>{s.title}</b>
                <p class="sub">{s.body}</p>
              </div>
            </li>
          {/each}
        </ol>
        <div class="pad sub" style="border-top: 1px solid var(--line)">
          Everything here is written for the first time when you save.
        </div>
      </div>
    {/if}
  {/if}

  {#if problem}
    <div class="notices">
      <div class="notice bad">
        <Icon name="alert" />
        <div class="msg"><div class="note refusal">{problem}</div></div>
      </div>
    </div>
  {/if}

  <!-- The answer to an explicit Validate, beside the session it describes.
       `checked` is what separates "would pass" from "not asked": both are
       `verdict === null`, and a green line that appears before the user has
       asked anything would be a claim about a document nobody checked. -->
  {#if checked}
    <div class="panel">
      {#if verdict}
        <div class="refusal">{verdict}</div>
      {:else}
        <div class="sub">This config would save.</div>
      {/if}
    </div>
  {/if}

  <!-- The gate above is on `payload.kind` rather than on `v` because the
       fresh-setup heading renders with no view at all; this is where the
       narrowing that gate gave up is put back, once, for the panel props. -->
  {#if v}
    <div class="settings">
      {#if showNav}
        <Nav
          items={NAV_ITEMS}
          active={tab}
          dirty={touchedList}
          doctorCount={doctorCount}
          onSelect={(id) => (tab = id as SubTab)}
          controls="subtab-body"
          label="Configuration sections"
        />
      {/if}

      <div class="settings-main">
        <!-- Embedded, the app's pane is the one true tabpanel; standalone this
             is it. The id stays either way because the rail's aria-controls
             points at it. -->
        <div
          id="subtab-body"
          role={showNav ? "tabpanel" : undefined}
          aria-labelledby={showNav ? `tab-${tab}` : undefined}
        >
          {#if tab === "Overview"}
            <div class="panel">
              <h2>Gateway</h2>
              <div class="pad">
                <div class="stats">
                  <div class="stat">
                    <div class="k">listen</div>
                    <div class="v">{v.listen}</div>
                  </div>
                  <div class="stat">
                    <div class="k">routes</div>
                    <div class="v">{v.routes.length}</div>
                  </div>
                  <div class="stat">
                    <div class="k">providers</div>
                    <div class="v">{v.providers.length}</div>
                  </div>
                  <div class="stat">
                    <div class="k">search</div>
                    <div class="v">{v.search ? v.search.provider : "off"}</div>
                  </div>
                </div>
              </div>
              <div class="pad sub" style="border-top: 1px solid var(--line)">
                config <code>{configPath || "…"}</code>
              </div>
            </div>
          {:else if tab === "Providers"}
            <Providers
              providers={v.providers as ProviderView[]}
              {stagedKeys}
              {busy}
              changed={touched.includes("Providers")}
              onAdd={addProvider}
              onRemove={removeProvider}
              onSetBaseUrl={setProviderBaseUrl}
              onSetHeader={setProviderHeader}
              onRemoveHeader={removeProviderHeader}
              onKeyEnv={setKeyEnv}
              onStageKey={stageKey}
              onUnstageKey={unstageKey}
              error={null}
            />
          {:else if tab === "Search"}
            <Search
              search={v.search}
              {stagedKeys}
              {busy}
              changed={touched.includes("Search")}
              onSearch={setSearch}
              onAddSearch={addSearch}
              onRemoveSearch={removeSearch}
              onStageKey={stageKey}
              onUnstageKey={unstageKey}
              error={null}
            />
          {:else if tab === "Routes"}
            <Routes
              routes={v.routes}
              providers={v.providers as ProviderView[]}
              {busy}
              changed={touched.includes("Routes")}
              onAdd={(args) => apply("add-route", args, "Routes")}
              onRemove={(id) => apply("remove-route", { id }, "Routes")}
              onSetScalar={setRouteScalar}
              onStrategy={setStrategy}
              onAddTarget={addTarget}
              onRemoveTarget={removeTarget}
              onMoveTarget={moveTarget}
              onPeakHours={setPeakHours}
              onSetTargetEnabled={setTargetEnabled}
              onFetchModels={fetchModels}
              onSetAffinity={setAffinity}
              onSetPeakAware={setPeakAware}
              error={null}
            />
            <Safeguards
              safeguards={v.safeguards ?? null}
              routes={v.routes}
              {busy}
              onSet={setSafeguards}
              onRemove={removeSafeguards}
            />
          {:else if tab === "Doctor"}
            <Doctor {checks} path={configPath} {dirty} />
          {/if}
        </div>

        <!-- Last in the DOM so `position: sticky; bottom` pins it to the bottom
             of the app's scroll pane, not to the top of the content. -->
        <div class="savebar">
          <span class="sub">
            {status}
            Nothing is written until you save.
          </span>
          <div class="actions">
            <button class="primary" onclick={save} disabled={busy || !dirty}>Save</button>
            <button class="ghost" onclick={discard} disabled={busy || !dirty}>Discard changes</button>
            <!-- Enabled regardless of `dirty`: asking whether the file on disk
                 would save is a fair question on a fresh, unedited session, and
                 gating it on an edit would hide the one check that reports on a
                 first-run config. -->
            <button class="ghost" onclick={validate} disabled={busy}>Validate</button>
          </div>
        </div>
      </div>
    </div>
  {/if}
{/if}

<style>
  /* Embedded mode has no rail of its own — the app's rail is the navigation —
     so the two-column layout collapses to the pane alone. */
  .settings {
    display: flex;
    align-items: flex-start;
    gap: 14px;
  }

  .settings-main {
    flex: 1 1 auto;
    min-width: 0;
  }

  /* Standalone (the tests, and any future host without its own rail): the nav
     is a card beside the pane rather than the window's chrome. */
  .settings > :global(.rail) {
    flex: none;
    width: 188px;
    border: 1px solid var(--line);
    border-radius: var(--r-2);
    background: var(--panel);
  }

  /* The fresh-setup walkthrough. Numbered because it *is* a sequence: nothing
     resolves without a provider, a route needs one to point at, and a key is
     only committed by the Save that follows. The markers read as a checklist,
     which is what makes the step already satisfied show as done rather than as
     a count that restarted. */
  .steps {
    list-style: none;
    margin: 0;
    padding: 6px 14px 14px;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .steps li {
    display: flex;
    align-items: flex-start;
    gap: 10px;
  }

  .steps li p {
    margin: 2px 0 0;
  }

  .stepn {
    flex: none;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font-size: 11px;
    font-weight: 600;
    background: var(--chip);
    color: var(--ink-dim);
  }

  .stepn.done {
    background: var(--ok);
    color: var(--accent-ink);
  }
</style>
