import { describe, expect, it } from "vitest";
import { TerminalSizeTracker, claimsOnFit } from "../terminalSize";

const DESK = { cols: 178, rows: 32 };
const PHONE = { cols: 66, rows: 40 };

describe("TerminalSizeTracker (WI-1089)", () => {
  it("draws at the fitted size and asks for it before the engine names a size", () => {
    const t = new TerminalSizeTracker();
    t.fit(PHONE);
    expect(t.target()).toEqual(PHONE);
    expect(t.request()).toEqual(PHONE);
    expect(t.foreign()).toBeNull();
  });

  it("draws a snapshot at the PTY's size, not its own", () => {
    const t = new TerminalSizeTracker();
    t.fit(PHONE);
    t.announce(DESK, true);
    // The stream is painted for 178 columns: drawing it at 66 is the ghost bug.
    expect(t.target()).toEqual(DESK);
    // A freshly opened pane still owns the size and asks for its own.
    expect(t.owner).toBe(true);
    expect(t.request()).toEqual(PHONE);
    t.announce(PHONE, false);
    expect(t.target()).toEqual(PHONE);
    expect(t.owner).toBe(true);
  });

  it("follows another viewer's resize and stops asking for its own", () => {
    const phone = new TerminalSizeTracker();
    phone.fit(PHONE);
    phone.announce(PHONE, true);
    expect(phone.request()).toBeNull(); // already the PTY's size

    phone.announce(DESK, false); // the desktop took the size
    expect(phone.owner).toBe(false);
    expect(phone.target()).toEqual(DESK);
    expect(phone.request()).toBeNull(); // an idle refit or reconnect takes nothing
    expect(phone.foreign()).toEqual(DESK);

    phone.claim(); // the person typed or tapped "fit" on the phone
    expect(phone.request()).toEqual(PHONE);
    phone.announce(PHONE, false);
    expect(phone.owner).toBe(true);
    expect(phone.foreign()).toBeNull();
  });

  it("treats a late echo of its own earlier request as its own", () => {
    const t = new TerminalSizeTracker();
    t.fit({ cols: 100, rows: 30 });
    t.announce(DESK, true);
    t.request();
    t.fit({ cols: 120, rows: 30 });
    t.request();
    t.announce({ cols: 100, rows: 30 }, false);
    expect(t.owner).toBe(true);
    t.announce({ cols: 120, rows: 30 }, false);
    expect(t.owner).toBe(true);
    expect(t.target()).toEqual({ cols: 120, rows: 30 });
  });

  it("yields on reattach when the size moved while it was away", () => {
    const desk = new TerminalSizeTracker();
    desk.fit(DESK);
    desk.announce(DESK, true);
    // Disconnected; the phone resized the PTY and the frame reached no one.
    desk.announce(PHONE, true);
    expect(desk.owner).toBe(false);
    expect(desk.request()).toBeNull();
  });

  it("reports a host resize, not the first fit or a same-size refit", () => {
    const t = new TerminalSizeTracker();
    expect(t.fit(PHONE)).toBe(false);
    expect(t.fit(PHONE)).toBe(false);
    expect(t.fit({ cols: 66, rows: 24 })).toBe(true);
  });

  it("keeps ownership across a multi-frame mobile keyboard resize burst (WI-5066)", () => {
    const phone = new TerminalSizeTracker();
    phone.fit(PHONE);
    phone.announce(PHONE, true);

    // Simulate a 12-frame soft-keyboard animation shrinking rows 40 -> 28.
    const frames: { cols: number; rows: number }[] = [];
    for (let rows = 39; rows >= 28; rows -= 1) {
      const next = { cols: 66, rows };
      frames.push(next);
      phone.fit(next);
      expect(phone.request()).toEqual(next);
    }

    // Late echoes of the earliest frames must still be recognized as ours,
    // never flipping ownership or flashing "Fit to this screen".
    for (const echoed of frames) {
      phone.announce(echoed, false);
      expect(phone.owner).toBe(true);
      expect(phone.foreign()).toBeNull();
    }
    expect(phone.target()).toEqual({ cols: 66, rows: 28 });
  });

  it("deduplicates identical in-flight requests and allows re-sending after clearPending (WI-5066)", () => {
    const phone = new TerminalSizeTracker();
    phone.fit(PHONE);
    phone.announce(DESK, true);

    expect(phone.request()).toEqual(PHONE);
    // Already in flight: repeated refits before the echo do not spam resize frames.
    expect(phone.request()).toBeNull();

    // After a socket reconnect, clearPending allows sending the fitted size again.
    phone.clearPending();
    expect(phone.request()).toEqual(PHONE);
  });
});

describe("claimsOnFit (WI-5675)", () => {
  const base = { resized: false, firstFit: false, focused: false, parked: false };

  it("claims on the first fit of an active pane that is not yet focused", () => {
    expect(claimsOnFit({ ...base, firstFit: true })).toBe(true);
  });

  it("never claims for a parked pane, even on its first fit", () => {
    expect(claimsOnFit({ ...base, firstFit: true, parked: true })).toBe(false);
    expect(claimsOnFit({ ...base, resized: true, focused: true, parked: true })).toBe(false);
  });

  it("keeps the focused-resize rule after the first fit", () => {
    expect(claimsOnFit({ ...base, resized: true, focused: true })).toBe(true);
    expect(claimsOnFit({ ...base, resized: true })).toBe(false);
    expect(claimsOnFit(base)).toBe(false);
  });

  it("lets a new active pane that lost ownership to the initial 80x24 take it back", () => {
    const t = new TerminalSizeTracker();
    t.announce({ cols: 80, rows: 24 }, true);
    t.announce({ cols: 80, rows: 25 }, false); // an unasked resize frame
    expect(t.owner).toBe(false);
    const firstFit = t.fitted === null;
    t.fit(DESK);
    if (claimsOnFit({ ...base, firstFit })) t.claim();
    expect(t.request()).toEqual(DESK);
  });
});
