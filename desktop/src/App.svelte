<script lang="ts">
  import { onMount } from "svelte";
  import * as api from "./lib/api";
  import { attach, autostart, cli, lastError, status, update } from "./lib/stores";
  import type { CliStatus, SettingsSection, UpdateStatus } from "./lib/types";
  import Icon from "./lib/Icon.svelte";
  import Nav from "./lib/Nav.svelte";
  import Settings from "./routes/Settings.svelte";
  import Logs from "./routes/Logs.svelte";

  /// The rail. One list, one level: the config sections and the log view are
  /// peers, so nothing has a tab strip stacked under a tab strip.
  const NAV = [
    { id: "Overview", label: "Overview", icon: "home" },
    { id: "Providers", label: "Providers", icon: "server" },
    { id: "Search", label: "Search", icon: "globe" },
    { id: "Routes", label: "Routes", icon: "route" },
    { id: "Doctor", label: "Doctor", icon: "pulse" },
    { id: "logs", label: "Logs", icon: "terminal" },
  ] as const;

  /// The config section last shown. Kept while Logs is selected too, so going
  /// to the logs and back lands where the user left.
  let section: SettingsSection = "Overview";
  let showLogs = false;
  let autostartBox: HTMLInputElement | null = null;

  /// What the embedded Settings pane reports upward, for the rail's markers.
  /// The pane stays mounted while Logs is showing, so a dot or a count does not
  /// vanish just because the logs are on screen.
  let dirtyPanels: string[] = [];
  let doctorCount = 0;

  // Stable identities: the pane calls these from an effect, so a fresh closure
  // every render would re-trigger that effect on every pass.
  const reportDirty = (panels: string[]) => (dirtyPanels = panels);
  const reportDoctor = (n: number) => (doctorCount = n);

  $: active = showLogs ? "logs" : section;

  // Session-only: a dismissal is not a decision never to install, so the next
  // launch offers again.
  let cliDismissed = false;
  let cliBusy = false;
  let cliNote: string | null = null;
  let updateDismissed = false;

  function go(id: string) {
    if (id === "logs") {
      showLogs = true;
    } else {
      showLogs = false;
      section = id as SettingsSection;
    }
  }

  // Both arrive by event; this only seeds the first paint, for the window
  // between `attach()` and the first event.
  onMount(async () => {
    await attach();
    status.set(await api.status());
    autostart.set(await api.autostartEnabled());
    cli.set(await api.cliStatus());
    // The launch check runs in Rust's `setup`, so it can land before the
    // listeners above exist. This is the catch-up read.
    update.set(await api.updateStatus());
  });

  async function toggleAutostart() {
    lastError.set(null);
    // The command applies the change and reports what actually took effect,
    // which may differ from the ask.
    const actual = await api.autostartSet(!$autostart);
    // The click flips the DOM box before the platform answers, and Svelte only
    // re-applies a `checked={}` binding when the expression *changes*. A toggle
    // the platform refused leaves the store at `false` — unchanged — so Svelte
    // never re-renders the input and the box would go on claiming login-start is
    // on, right below an error saying it is not. Re-assert it from the state the
    // command reported, which is what the plist actually says.
    if (autostartBox) autostartBox.checked = actual;
  }

  /// What to offer, if anything. `null` means there is nothing to do: a CLI is
  /// ready, or there is no install source at all (`Unavailable` — a dev build).
  ///
  /// A mismatch is offered regardless of `payload`: on macOS the install
  /// downloads from the release rather than copying the bundle's payload, so a
  /// stale CLI is still fixable there. Gating on `payload` hid the only way to
  /// fix one.
  function offerFor(s: CliStatus | null): { text: string; action: string } | null {
    if (s === null) return null;
    switch (s.state) {
      case "missing":
        return {
          text: "The turnpike CLI is not installed on this machine.",
          action: "Install",
        };
      case "versionMismatch":
        return {
          text: `The turnpike CLI here is ${s.found}, but this app needs ${s.expected}.`,
          action: "Reinstall",
        };
      default:
        return null;
    }
  }

  $: offer = cliDismissed ? null : offerFor($cli);

  /// What to say about the updater, if anything.
  ///
  /// `action` is the install button, `dismiss` the way to put the banner away.
  /// Both null while the app is mid-update: there is nothing useful to press
  /// once the download has started, and offering "Later" then would lie.
  function offerUpdate(s: UpdateStatus | null): {
    text: string;
    action: string | null;
    dismiss: string | null;
    bad: boolean;
  } | null {
    if (s === null) return null;
    switch (s.state) {
      case "checking":
        return { text: "Checking for updates…", action: null, dismiss: null, bad: false };
      case "current":
        return {
          text: `turnpike ${s.version} is the latest version.`,
          action: null,
          dismiss: "Dismiss",
          bad: false,
        };
      case "available":
        return {
          text: s.notes
            ? `turnpike ${s.version} is available (you have ${s.current}).\n\n${s.notes}`
            : `turnpike ${s.version} is available (you have ${s.current}).`,
          action: `Install ${s.version}`,
          dismiss: "Later",
          bad: false,
        };
      case "downloading":
        return {
          text: `Downloading turnpike ${s.version}…`,
          action: null,
          dismiss: null,
          bad: false,
        };
      case "installing":
        return {
          text: `Installing turnpike ${s.version}…`,
          action: null,
          dismiss: null,
          bad: false,
        };
      case "failed":
        return { text: s.reason, action: null, dismiss: "Dismiss", bad: true };
    }
  }

  $: updateOffer = updateDismissed ? null : offerUpdate($update);

  /// On success the app is already restarting, so there is nothing to await.
  /// A failure comes back as the `failed` banner, and the update stays pending
  /// so Install can be pressed again.
  async function installUpdate() {
    updateDismissed = false;
    try {
      await api.updateInstall();
    } catch {
      // Reported through the banner.
    }
  }

  async function installCli() {
    cliBusy = true;
    lastError.set(null);
    try {
      const result = await api.cliInstall();
      cli.set(result.status);
      cliNote = result.note;
      // A no-op when the gateway is already running, so this covers the case
      // where there was nothing to run yet without restarting a live gateway in
      // the mismatch case — Restart is right there in the top bar for that.
      await api.start();
    } catch (e) {
      lastError.set(String(e));
    } finally {
      cliBusy = false;
    }
  }

  function label(s: typeof $status): string {
    switch (s.state) {
      case "stopped":
        return "stopped";
      case "starting":
        return "starting…";
      case "stopping":
        return "stopping…";
      case "running":
        return `running on ${s.listen} — ${s.routes} ${
          s.routes === 1 ? "route" : "routes"
        }`;
      case "crashed":
        return `crashed — restart ${s.restarts} in ${(s.in_ms / 1000).toFixed(1)}s`;
      case "failed":
        return `failed — ${s.reason}`;
    }
  }

  const tone = (s: typeof $status) =>
    s.state === "running"
      ? "ok"
      : s.state === "failed"
        ? "bad"
        : s.state === "stopped"
          ? ""
          : "busy";

  $: running = $status.state === "running" || $status.state === "starting";
  $: stoppable = running || $status.state === "crashed";
</script>

<div class="shell">
  <!-- `deep` so the whole header drags, including the pill's inner spans;
       buttons and the login switch are interactive elements and still block
       it (Tauri's drag.js checks the composed path). -->
  <header class="appbar" data-tauri-drag-region="deep">
    <span class="brand">turnpike</span>
    <span class="pill" title={label($status)}>
      <span class="dot {tone($status)}"></span>
      <span>{label($status)}</span>
    </span>
    <span class="spacer"></span>
    <div class="appbar-actions">
      <button on:click={api.start} disabled={running}>
        <Icon name="play" size={13} />Start
      </button>
      <button on:click={api.stop} disabled={!stoppable}>
        <Icon name="stop" size={13} />Stop
      </button>
      <button on:click={api.restart} disabled={!running}>
        <Icon name="restart" size={13} />Restart
      </button>
      <label class="check">
        <input
          type="checkbox"
          checked={$autostart}
          bind:this={autostartBox}
          on:change={toggleAutostart}
        />
        <span>Start at login</span>
      </label>
    </div>
  </header>

  <div class="main">
    <Nav
      items={[...NAV]}
      active={active}
      dirty={dirtyPanels}
      doctorCount={doctorCount}
      onSelect={go}
      controls="pane-body"
    />

    <div class="content">
      {#if $lastError || offer || cliNote || updateOffer}
        <div class="noticebar">
          {#if $lastError}
            <div class="notice bad">
              <Icon name="alert" />
              <div class="msg">
                <div class="sub note" style="color: var(--bad)">{$lastError}</div>
              </div>
            </div>
          {/if}

          {#if offer}
            <div class="notice">
              <Icon name="download" />
              <div class="msg">
                <div class="sub">{offer.text}</div>
                <div class="actions">
                  <button class="primary" on:click={installCli} disabled={cliBusy}>
                    {cliBusy ? "Installing…" : offer.action}
                  </button>
                  <button class="ghost" on:click={() => (cliDismissed = true)} disabled={cliBusy}>
                    Later
                  </button>
                </div>
              </div>
            </div>
          {/if}

          {#if cliNote}
            <div class="notice ok">
              <Icon name="check" />
              <div class="msg"><div class="sub note">{cliNote}</div></div>
            </div>
          {/if}

          {#if updateOffer}
            <div class="notice" class:bad={updateOffer.bad}>
              <Icon name={updateOffer.bad ? "alert" : "info"} />
              <div class="msg">
                <div class="sub note" style={updateOffer.bad ? "color: var(--bad)" : ""}>
                  {updateOffer.text}
                </div>
                <div class="actions">
                  {#if updateOffer.action}
                    <button class="primary" on:click={installUpdate}>{updateOffer.action}</button>
                  {/if}
                  {#if updateOffer.dismiss}
                    <button class="ghost" on:click={() => (updateDismissed = true)}>
                      {updateOffer.dismiss}
                    </button>
                  {/if}
                </div>
              </div>
            </div>
          {/if}
        </div>
      {/if}

      <div
        class="pane"
        id="pane-body"
        role="tabpanel"
        aria-labelledby={showLogs ? "tab-logs" : `tab-${section}`}
      >
        <!-- Kept mounted while the logs are showing: the staged session lives
             here, and unmounting it would throw away an unsaved edit behind
             the user's back. Logs is the only view that is conditionally
             mounted. -->
        <div class="view" hidden={showLogs}>
          <Settings
            {section}
            showNav={false}
            onDirty={reportDirty}
            onDoctorCount={reportDoctor}
          />
        </div>

        {#if showLogs}
          <div class="view view-fill"><Logs /></div>
        {/if}
      </div>
    </div>
  </div>
</div>
