<script lang="ts">
  /// A small inline-SVG icon set — no dependency, no sprite, one element.
  ///
  /// Every icon is `aria-hidden`: they decorate a control whose accessible name
  /// comes from its text, and an SVG with a `<title>` would join that name.
  /// Sizing follows the font; color is `currentColor`.
  let { name, size = 16 }: { name: string; size?: number } = $props();
</script>

<svg
  width={size}
  height={size}
  viewBox="0 0 24 24"
  fill="none"
  stroke="currentColor"
  stroke-width="1.8"
  stroke-linecap="round"
  stroke-linejoin="round"
  aria-hidden="true"
  focusable="false"
>
  {#if name === "play"}
    <path d="M7 4.8v14.4l12.2-7.2z" fill="currentColor" stroke="none" />
  {:else if name === "stop"}
    <rect x="6" y="6" width="12" height="12" rx="1.6" fill="currentColor" stroke="none" />
  {:else if name === "restart"}
    <path d="M20 12a8 8 0 1 1-2.34-5.66" />
    <path d="M20 4v6h-6" />
  {:else if name === "home"}
    <path d="M3 10.5 12 3l9 7.5" />
    <path d="M5.5 9v11.5h13V9" />
  {:else if name === "server"}
    <rect x="3" y="4" width="18" height="7" rx="2" />
    <rect x="3" y="13" width="18" height="7" rx="2" />
    <path d="M7 7.5h.01M7 16.5h.01" />
  {:else if name === "globe"}
    <circle cx="12" cy="12" r="9" />
    <path d="M3 12h18" />
    <path d="M12 3c2.4 2.5 3.7 5.6 3.7 9s-1.3 6.5-3.7 9c-2.4-2.5-3.7-5.6-3.7-9S9.6 5.5 12 3z" />
  {:else if name === "route"}
    <circle cx="6" cy="18.5" r="2.5" />
    <circle cx="18" cy="5.5" r="2.5" />
    <path d="M8.5 18.5H15a3.5 3.5 0 0 0 0-7H9a3.5 3.5 0 0 1 0-7h6.5" />
  {:else if name === "pulse"}
    <path d="M3 12h4l2.2-6.5 4.3 13L15.5 12H21" />
  {:else if name === "terminal"}
    <rect x="3" y="4" width="18" height="16" rx="2" />
    <path d="m7 9 3 3-3 3M13 15h4" />
  {:else if name === "alert"}
    <path d="M12 4 2.7 20h18.6z" />
    <path d="M12 10v4M12 17h.01" />
  {:else if name === "check"}
    <path d="m4 12.5 5 5 11-11" />
  {:else if name === "info"}
    <circle cx="12" cy="12" r="9" />
    <path d="M12 11v6M12 7.5h.01" />
  {:else if name === "download"}
    <path d="M12 3v12M7.2 10.2 12 15l4.8-4.8" />
    <path d="M5 20h14" />
  {:else if name === "chevron"}
    <path d="m9 6 6 6-6 6" />
  {/if}
</svg>
