// WI-5675: the WebGL renderer attaches after the first fit, so the pane must
// refit and repaint when it resolves instead of keeping the pre-fit 80x24 box.
import { render } from "@solidjs/testing-library";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const disposable = { dispose() {} };

type FakeTermLike = { refreshed: Array<[number, number]> };
const state: { term: FakeTermLike | null; resolve: ((d: (() => void) | null) => void) | null } = {
  term: null,
  resolve: null,
};

vi.mock("@xterm/xterm/css/xterm.css", () => ({}));
vi.mock("@xterm/xterm", () => {
  class FakeTerm {
    options: Record<string, unknown> = {};
    cols = 80;
    rows = 24;
    refreshed: Array<[number, number]> = [];
    textarea = document.createElement("textarea");
    parser = { registerOscHandler: () => disposable };
    buffer = { active: { viewportY: 0, baseY: 0 } };
    loadAddon() {}
    onScroll() {
      return disposable;
    }
    onRender() {
      return disposable;
    }
    onTitleChange() {
      return disposable;
    }
    onBell() {
      return disposable;
    }
    onData() {
      return disposable;
    }
    onSelectionChange() {
      return disposable;
    }
    attachCustomKeyEventHandler() {}
    clearSelection() {}
    scrollLines() {}
    paste() {}
    focus() {}
    resize(cols: number, rows: number) {
      this.cols = cols;
      this.rows = rows;
    }
    refresh(a: number, b: number) {
      this.refreshed.push([a, b]);
    }
    open(el: HTMLElement) {
      el.appendChild(document.createElement("div"));
    }
    dispose() {}
  }
  return { Terminal: FakeTerm };
});
vi.mock("@xterm/addon-fit", () => ({
  FitAddon: class {
    fit() {}
    proposeDimensions() {
      return { cols: 120, rows: 40 };
    }
  },
}));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: class {} }));
vi.mock("@xterm/addon-search", () => ({
  SearchAddon: class {
    onDidChangeResults() {
      return disposable;
    }
    findNext() {}
    findPrevious() {}
    clearDecorations() {}
  },
}));
vi.mock("../terminalRenderer", async (orig) => ({
  ...(await orig<typeof import("../terminalRenderer")>()),
  attachWebglRenderer: (t: FakeTermLike) => {
    state.term = t;
    return new Promise((res) => {
      state.resolve = res;
    });
  },
}));

import Terminal from "../Terminal";
import { resetInitialAttaches } from "../initialAttachSlots";
import { fakeVogt } from "./harness";

beforeEach(() => {
  resetInitialAttaches();
  state.term = null;
  state.resolve = null;
  vi.stubGlobal(
    "WebSocket",
    class extends EventTarget {
      readyState = 0;
      send() {}
      close() {}
    },
  );
  Object.defineProperty(HTMLElement.prototype, "clientWidth", { configurable: true, value: 900 });
  Object.defineProperty(HTMLElement.prototype, "clientHeight", { configurable: true, value: 600 });
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("webgl attach (WI-5675)", () => {
  it("refreshes the full viewport once the renderer resolves", async () => {
    fakeVogt();
    render(() => <Terminal sessionId="s1" />);
    const term = state.term;
    if (!term || !state.resolve) throw new Error("renderer was not requested");
    const before = term.refreshed.length;
    state.resolve(() => {});
    await new Promise((r) => setTimeout(r, 50));
    expect(term.refreshed.length).toBeGreaterThan(before);
    expect(term.refreshed[term.refreshed.length - 1]).toEqual([0, 39]);
  });
});
