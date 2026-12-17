import { describe, expect, it } from "vitest";
import { render, screen, waitFor } from "@testing-library/svelte";
import { userEvent } from "@testing-library/user-event";
import Safeguards from "./Safeguards.svelte";
import type { RouteView, SafeguardsView } from "../../lib/types";

/// `[safeguards]` — Auto mode checks, rendered as its own card on the Routes
/// panel. The states this file pins:
///
/// 1. **The block always renders controls**, including when no `[safeguards]`
///    table exists yet: unlike `[search]`, the useful control IS choosing a
///    route, so there is no "Add [search]"-style button first.
/// 2. **A stored `review_route` that does not resolve stays visible** — unknown
///    id or a route with no enabled target — because those are the two states
///    `doctor`'s `safeguards-review` warns on and this card is where they get
///    fixed.
/// 3. **A refused op re-asserts the control** from the prop: Svelte only
///    re-applies `value={…}` when the expression changes, so a declined pick
///    would otherwise remain on screen as if it had landed.

const route = (over: Partial<RouteView> = {}): RouteView => ({
  id: "claude-sonnet-5",
  strategy: "static",
  cache_affinity: false,
  respect_peak_hours: false,
  display_name: null,
  context_tokens: null,
  targets: [
    {
      provider: "zen",
      model: "claude-sonnet-4-5",
      display_name: null,
      context_tokens: null,
      peak_hours: [],
      enabled: true,
      spec: null,
    },
  ],
  ...over,
});

const safeguards = (over: Partial<SafeguardsView> = {}): SafeguardsView => ({
  review_route: "claude-sonnet-5",
  timeout_secs: 30,
  ...over,
});

function mount(
  over: {
    safeguards?: SafeguardsView | null;
    routes?: RouteView[];
    busy?: boolean;
  } = {},
  handlers: Partial<Record<string, unknown>> = {},
) {
  return render(Safeguards, {
    props: {
      safeguards: null,
      routes: [route()],
      busy: false,
      onSet: async () => true,
      onRemove: async () => true,
      ...over,
      ...handlers,
    },
  });
}

describe("Safeguards — the off state", () => {
  it("renders Off, every configured route, and the default timeout", () => {
    mount({ safeguards: null, routes: [route(), route({ id: "deepseek-v4" })] });

    const select = screen.getByLabelText("review route") as HTMLSelectElement;
    expect(select.value).toBe("");
    expect([...select.options].map((o) => o.value)).toEqual([
      "",
      "claude-sonnet-5",
      "deepseek-v4",
    ]);
    expect(screen.getByLabelText("timeout (s)")).toHaveValue(30);
    // No table exists yet, so there is nothing to remove. The controls stay,
    // since picking a route is what creates the block.
    expect(screen.queryByRole("button", { name: "Remove [safeguards]" })).not.toBeInTheDocument();
  });

  it("sends review_route when a route is picked", async () => {
    const seen: Array<Record<string, unknown>> = [];
    mount(
      { safeguards: null, routes: [route(), route({ id: "deepseek-v4" })] },
      {
        onSet: async (args: Record<string, unknown>) => {
          seen.push(args);
          return true;
        },
      },
    );

    await userEvent.selectOptions(screen.getByLabelText("review route"), "deepseek-v4");
    expect(seen).toEqual([{ review_route: "deepseek-v4" }]);
  });
});

describe("Safeguards — the stored review route", () => {
  it("sends clear_review_route when Off is picked", async () => {
    const seen: Array<Record<string, unknown>> = [];
    mount(
      { safeguards: safeguards() },
      {
        onSet: async (args: Record<string, unknown>) => {
          seen.push(args);
          return true;
        },
      },
    );

    await userEvent.selectOptions(screen.getByLabelText("review route"), "");
    // Not `{ review_route: null }`: `Option<String>` conflates an omitted field
    // with JSON null, so the CLI has an explicit clear flag.
    expect(seen).toEqual([{ clear_review_route: true }]);
  });

  it("keeps an unknown route visible and selected, with a warning", () => {
    mount({ safeguards: safeguards({ review_route: "claude-opus-5" }) });

    const select = screen.getByLabelText("review route") as HTMLSelectElement;
    expect(select.value).toBe("claude-opus-5");
    const unknown = [...select.options].find((o) => o.value === "claude-opus-5");
    expect(unknown?.textContent).toContain("not configured");
    // The badge names the same state `safeguards-review` lints.
    expect(screen.getByText("not configured")).toBeInTheDocument();
    expect(screen.queryByText("no enabled target")).not.toBeInTheDocument();
  });

  it("warns when the configured route has no enabled target", () => {
    const disabled = route({
      targets: [
        {
          provider: "zen",
          model: "claude-sonnet-4-5",
          display_name: null,
          context_tokens: null,
          peak_hours: [],
          enabled: false,
          spec: null,
        },
      ],
    });
    mount({ safeguards: safeguards(), routes: [disabled] });

    expect(screen.getByText("no enabled target")).toBeInTheDocument();
    expect(screen.queryByText("not configured")).not.toBeInTheDocument();
  });

  it("shows neither warning for a resolvable route", () => {
    mount({ safeguards: safeguards() });
    expect(screen.queryByText("not configured")).not.toBeInTheDocument();
    expect(screen.queryByText("no enabled target")).not.toBeInTheDocument();
  });
});

describe("Safeguards — timeout", () => {
  it("sends timeout_secs as a number, not the input's string", async () => {
    const seen: Array<Record<string, unknown>> = [];
    mount(
      { safeguards: safeguards() },
      {
        onSet: async (args: Record<string, unknown>) => {
          seen.push(args);
          return true;
        },
      },
    );

    // The handler is `onchange`, so the value sends on blur, not per keystroke.
    const input = screen.getByLabelText("timeout (s)");
    await userEvent.clear(input);
    await userEvent.type(input, "15");
    await userEvent.tab();

    expect(seen).toEqual([{ timeout_secs: 15 }]);
  });

  it("refuses an invalid timeout locally and restores the field", async () => {
    const seen: Array<Record<string, unknown>> = [];
    mount(
      { safeguards: safeguards({ timeout_secs: 30 }) },
      {
        onSet: async (args: Record<string, unknown>) => {
          seen.push(args);
          return true;
        },
      },
    );

    const input = screen.getByLabelText("timeout (s)") as HTMLInputElement;
    await userEvent.clear(input);
    await userEvent.type(input, "0");
    await userEvent.tab();

    // Nothing was sent and the field shows the value the document still holds.
    expect(seen).toEqual([]);
    expect(input.value).toBe("30");
  });
});

describe("Safeguards — Remove", () => {
  it("renders Remove only when the table exists and delegates to onRemove", async () => {
    let removed = 0;
    const { unmount } = mount(
      { safeguards: null },
      {
        onRemove: async () => {
          removed += 1;
          return true;
        },
      },
    );
    expect(screen.queryByRole("button", { name: "Remove [safeguards]" })).not.toBeInTheDocument();
    unmount();

    mount(
      { safeguards: safeguards() },
      {
        onRemove: async () => {
          removed += 1;
          return true;
        },
      },
    );
    await userEvent.click(screen.getByRole("button", { name: "Remove [safeguards]" }));
    expect(removed).toBe(1);
  });
});

describe("Safeguards — a refused op re-asserts the control", () => {
  it("restores the select from the prop when the op is declined", async () => {
    mount(
      { safeguards: safeguards(), routes: [route(), route({ id: "deepseek-v4" })] },
      { onSet: async () => false },
    );

    const select = screen.getByLabelText("review route") as HTMLSelectElement;
    await userEvent.selectOptions(select, "deepseek-v4");
    // Svelte re-applies `value={…}` only when the expression changes; a refused
    // op leaves the prop where it was, so the handler re-asserts the DOM value.
    await waitFor(() => expect(select.value).toBe("claude-sonnet-5"));
  });

  it("restores the timeout field when the op is declined", async () => {
    mount(
      { safeguards: safeguards({ timeout_secs: 30 }) },
      { onSet: async () => false },
    );

    const input = screen.getByLabelText("timeout (s)") as HTMLInputElement;
    await userEvent.clear(input);
    await userEvent.type(input, "15");
    await userEvent.tab();
    await waitFor(() => expect(input.value).toBe("30"));
  });
});

describe("Safeguards — busy and autofill", () => {
  it("disables every control while busy", () => {
    mount({ safeguards: safeguards(), busy: true });
    expect(screen.getByLabelText("review route")).toBeDisabled();
    expect(screen.getByLabelText("timeout (s)")).toBeDisabled();
    expect(screen.getByRole("button", { name: "Remove [safeguards]" })).toBeDisabled();
  });

  it("opts the timeout input out of autofill", () => {
    mount({ safeguards: safeguards() });
    const input = screen.getByLabelText("timeout (s)");
    expect(input).toHaveAttribute("autocomplete", "off");
    expect(input).toHaveAttribute("autocorrect", "off");
    expect(input).toHaveAttribute("spellcheck", "false");
  });
});
