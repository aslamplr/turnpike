<script lang="ts">
  import type { RouteView, SafeguardsView } from "../../lib/types";
  import { noAutofill } from "./kit.svelte";

  /// The `[safeguards]` block: Auto mode checks.
  ///
  /// The block is top-level in `config.toml`, not a field on a route — but it
  /// names a route and exists only to serve routes (a bridged route's provider
  /// cannot carry the Auto mode protocol), and `doctor`'s `safeguards-review`
  /// lint is route-scoped. So it renders on the Routes panel as its own card
  /// and is attributed to `Routes`.
  ///
  /// A stored `review_route` that does not resolve — a stale id, or a route
  /// with no enabled target — stays visible and editable rather than being
  /// collapsed to Off: those are the two states `safeguards-review` warns on,
  /// and this card is where the user fixes them.
  let {
    safeguards,
    routes,
    busy,
    onSet,
    onRemove,
  }: {
    /// `null` = the document has no `[safeguards]` table (the off state).
    safeguards: SafeguardsView | null;
    routes: RouteView[];
    busy: boolean;
    /// Resolves to whether the document changed: `false` is a refusal, and the
    /// controls re-assert themselves from it.
    onSet: (args: Record<string, unknown>) => Promise<boolean>;
    onRemove: () => Promise<boolean>;
  } = $props();

  /// The stored route id, or `""` for the Off option (also for a hand-written
  /// empty `review_route = ""`, which is not a route any select can name).
  const selected = $derived(safeguards?.review_route ?? "");
  const configured = $derived(
    selected === "" || routes.some((r) => r.id === selected),
  );
  const selectedRoute = $derived(routes.find((r) => r.id === selected) ?? null);
  const noEnabledTarget = $derived(
    selectedRoute !== null && selectedRoute.targets.every((t) => !t.enabled),
  );
  const timeout = $derived(safeguards?.timeout_secs ?? 30);

  async function onRouteChange(e: Event) {
    const el = e.currentTarget as HTMLSelectElement;
    const value = el.value;
    const ok =
      value === ""
        ? await onSet({ clear_review_route: true })
        : await onSet({ review_route: value });
    // Svelte re-applies `value={…}` only when the expression changes: a
    // refused op leaves the DOM showing the pick it declined, so re-assert
    // from the view the CLI still holds.
    if (!ok) el.value = selected;
  }

  async function onTimeoutChange(e: Event) {
    const el = e.currentTarget as HTMLInputElement;
    const n = Number(el.value);
    if (!Number.isInteger(n) || n < 1) {
      el.value = String(timeout);
      return;
    }
    const ok = await onSet({ timeout_secs: n });
    if (!ok) el.value = String(timeout);
  }
</script>

<div class="panel">
  <h2>Auto mode checks</h2>
  <div class="row">
    <div class="sub">
      In Auto mode Claude asks the provider to review each tool call before it runs.
      A bridged route's provider cannot receive that protocol, so turnpike runs the
      review itself through the route picked here. Off falls back to Claude Code's
      built-in check, which ends on 2027-02-16.
    </div>

    <div class="edit-fields">
      <label for="sg-route">review route</label>
      <select id="sg-route" value={selected} disabled={busy} onchange={onRouteChange}>
        <option value="">Off — no reviewer</option>
        {#each routes as r (r.id)}
          <option value={r.id}>{r.id}</option>
        {/each}
        {#if !configured}
          <option value={selected}>{selected} (not configured)</option>
        {/if}
      </select>
      <label for="sg-timeout">timeout (s)</label>
      <input
        id="sg-timeout"
        class="num"
        type="number"
        min="1"
        value={timeout}
        disabled={busy}
        onchange={onTimeoutChange}
        {...noAutofill}
      />
    </div>

    {#if !configured}
      <div class="row-head">
        <span class="badge warn">not configured</span>
        <span class="sub grow">
          This route is not in the config — doctor's safeguards-review warns until you
          point at a configured route or turn this off.
        </span>
      </div>
    {:else if noEnabledTarget}
      <div class="row-head">
        <span class="badge warn">no enabled target</span>
        <span class="sub grow">
          This route has no enabled target, so every review with pending tool calls comes
          back unsupported. Enable a target or pick another route.
        </span>
      </div>
    {/if}

    {#if safeguards !== null}
      <div class="actions">
        <button class="ghost bad" onclick={() => onRemove()} disabled={busy}>
          Remove [safeguards]
        </button>
      </div>
    {/if}
  </div>
</div>
