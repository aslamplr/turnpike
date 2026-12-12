<script lang="ts">
  import Icon from "./Icon.svelte";

  /// The section rail: one vertical tablist, used both by `App` (six items,
  /// Logs included) and by `Settings` when it is rendered on its own (five
  /// config sections, which is what its tests mount).
  ///
  /// Icons are decorative: the label span is the accessible name, and the dot
  /// and badge carry no text of their own beyond what they must (the count), so
  /// `textContent.trim()` of a clean tab is exactly its label.
  let {
    items,
    active,
    dirty = [],
    doctorCount = 0,
    onSelect,
    label = "Sections",
    controls,
  }: {
    items: Array<{ id: string; label: string; icon: string }>;
    active: string;
    dirty?: string[];
    doctorCount?: number;
    onSelect: (id: string) => void;
    label?: string;
    controls?: string;
  } = $props();

  /// Move focus and selection inside the rail. A tablist is one Tab stop plus
  /// arrow keys; without this a keyboard user would have to press Tab once per
  /// section to get past the rail and would have no way to move within it.
  function onKeydown(event: KeyboardEvent) {
    const i = items.findIndex((item) => item.id === active);
    if (i < 0) return;
    let next = i;
    switch (event.key) {
      case "ArrowDown":
        next = (i + 1) % items.length;
        break;
      case "ArrowUp":
        next = (i - 1 + items.length) % items.length;
        break;
      case "Home":
        next = 0;
        break;
      case "End":
        next = items.length - 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    const item = items[next];
    if (!item) return;
    onSelect(item.id);
    const list = event.currentTarget as HTMLElement;
    list.querySelector<HTMLButtonElement>(`#tab-${item.id}`)?.focus();
  }
</script>

<div
  class="rail"
  role="tablist"
  aria-orientation="vertical"
  aria-label={label}
  tabindex="-1"
  onkeydown={onKeydown}
>
  {#each items as item (item.id)}
    <button
      id="tab-{item.id}"
      class="navtab"
      role="tab"
      tabindex={active === item.id ? 0 : -1}
      aria-selected={active === item.id}
      aria-controls={controls}
      onclick={() => onSelect(item.id)}
    >
      <Icon name={item.icon} />
      <span class="navtab-label">{item.label}</span>
      {#if dirty.includes(item.label)}
        <span class="tabdot" title="unsaved changes"></span>
      {/if}
      {#if item.id === "Doctor" && doctorCount > 0}
        <span class="badge warn">{doctorCount}</span>
      {/if}
    </button>
  {/each}
</div>
