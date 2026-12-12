<script lang="ts">
  import { logs } from "../lib/stores";

  /// Follow the tail unless the reader has scrolled up to look at something.
  let stick = $state(true);
  let pre: HTMLPreElement | null = $state(null);

  $effect(() => {
    // The read is the subscription: an appended line re-runs this and re-pins
    // the scroll. The array's value is not otherwise used.
    void $logs;
    if (stick && pre) pre.scrollTop = pre.scrollHeight;
  });

  function onScroll() {
    if (!pre) return;
    stick = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 24;
  }

  function setFollow(on: boolean) {
    stick = on;
    if (on && pre) pre.scrollTop = pre.scrollHeight;
  }
</script>

<div class="panel logs-panel">
  <h2>
    Output
    <span class="spacer"></span>
    <span class="badge">{$logs.length} line{$logs.length === 1 ? "" : "s"}</span>
  </h2>

  <div class="logtools">
    <label class="switch">
      <input
        type="checkbox"
        checked={stick}
        onchange={(e) => setFollow((e.currentTarget as HTMLInputElement).checked)}
      />
      <span class="sub">Follow</span>
    </label>
    <span class="sub grow">stdout is the gateway's program output; stderr is diagnostics.</span>
    <button class="ghost" onclick={() => logs.set([])} disabled={$logs.length === 0}>Clear</button>
  </div>

  <pre class="logs" bind:this={pre} onscroll={onScroll}>{#if $logs.length === 0}<span
        class="meta">Nothing yet.</span>{/if}{#each $logs as l, i (i)}<span
        class={l.stream === "stderr" ? "err" : ""}>{l.line}
</span>{/each}</pre>
</div>
