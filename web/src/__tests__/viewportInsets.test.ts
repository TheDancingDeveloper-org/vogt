import { describe, expect, it } from "vitest";
import {
  applyVisualViewportInsets,
  keyboardInsetFor,
  viewportScrollChangesRows,
} from "../viewportInsets";

// The phone's bottom bar and the terminal dock sit on `--keyboard-inset`.
// A reader who pinch-zooms must not get a phantom keyboard (WI-79).
describe("keyboard inset from the visual viewport", () => {
  it("is zero with no keyboard at scale 1", () => {
    expect(keyboardInsetFor(915, { height: 915, scale: 1 })).toBe(0);
  });
  it("is the keyboard's height at scale 1", () => {
    expect(keyboardInsetFor(915, { height: 555, scale: 1 })).toBe(360);
  });
  it("is zero when the reader has pinch-zoomed and no keyboard is up", () => {
    // 1.3× zoom crops the visual viewport to 704 CSS px of a 915 px layout.
    expect(keyboardInsetFor(915, { height: 704, scale: 1.3 })).toBe(0);
    // The 6% zoom that left a ~55px band under the composer on the phone.
    expect(keyboardInsetFor(890, { height: 837, scale: 1.063 })).toBe(0);
  });
  it("still finds the keyboard while zoomed", () => {
    // Keyboard takes 360 of 915 layout px; the zoomed viewport covers the rest.
    expect(keyboardInsetFor(915, { height: 555 / 1.3, scale: 1.3 })).toBe(360);
  });
  it("falls back to zero without a visual viewport", () => {
    expect(keyboardInsetFor(915, null)).toBe(0);
  });
});

describe("viewportScrollChangesRows", () => {
  it("refits on the first event", () => {
    expect(viewportScrollChangesRows(null, 800, 13)).toBe(true);
  });
  it("ignores a scroll that moves the height by less than a row", () => {
    expect(viewportScrollChangesRows(800, 800, 13)).toBe(false);
    expect(viewportScrollChangesRows(800, 790, 13)).toBe(false);
  });
  it("refits once the height moves by a row", () => {
    expect(viewportScrollChangesRows(800, 787, 13)).toBe(true);
    expect(viewportScrollChangesRows(440, 800, 13)).toBe(true);
  });
});

describe("applyVisualViewportInsets (WI-5067)", () => {
  it("marks data-keyboard-open when the soft keyboard shrinks the visual viewport", () => {
    const root = document.createElement("html");
    const height = applyVisualViewportInsets(root, 412, 915, {
      width: 412,
      height: 555,
      scale: 1,
    });
    expect(height).toBe(555);
    expect(root.style.getPropertyValue("--app-width")).toBe("412px");
    expect(root.style.getPropertyValue("--app-height")).toBe("555px");
    expect(root.style.getPropertyValue("--keyboard-inset")).toBe("360px");
    expect(root.dataset.keyboardOpen).toBe("true");
  });

  it("clears data-keyboard-open when the keyboard closes so safe-area padding is preserved", () => {
    const root = document.createElement("html");
    applyVisualViewportInsets(root, 412, 915, {
      width: 412,
      height: 555,
      scale: 1,
    });
    expect(root.dataset.keyboardOpen).toBe("true");

    applyVisualViewportInsets(root, 412, 915, {
      width: 412,
      height: 915,
      scale: 1,
    });
    expect(root.style.getPropertyValue("--app-height")).toBe("915px");
    expect(root.style.getPropertyValue("--keyboard-inset")).toBe("0px");
    expect(root.dataset.keyboardOpen).toBeUndefined();
  });

  it("does not mark data-keyboard-open on pinch-zoom without a keyboard", () => {
    const root = document.createElement("html");
    applyVisualViewportInsets(root, 412, 915, {
      width: 317,
      height: 704,
      scale: 1.3,
    });
    expect(root.style.getPropertyValue("--keyboard-inset")).toBe("0px");
    expect(root.dataset.keyboardOpen).toBeUndefined();
  });
});
