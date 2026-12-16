// The Community view: forge triage kept out of the Inbox.
//
// Asserted against the real route table through the fake Vogt, so each
// "asked triage.x" is a claim about the URL a real Vogt would see.

import { describe, expect, it } from "vitest";
import { fireEvent, waitFor } from "@solidjs/testing-library";

import Community, { proposedBody } from "../Community";
import Projects from "../Projects";
import WorkItemDetail from "../WorkItemDetail";
import { APP_ROUTES } from "../routes";
import { fakeVogt, mountAt, refusal, workItem } from "./harness";

function row(over: Record<string, unknown> = {}) {
  return {
    id: "TT-1",
    project_slug: "alpha",
    forge: "github",
    repo: "acme/alpha",
    number: 12,
    kind: "issue",
    url: "https://github.com/acme/alpha/issues/12",
    title: "Crash on start",
    author: "reporter",
    state: "drafted",
    bucket: "needs_me",
    tier: 1,
    category: "bug",
    linked_work_ref: null,
    last_external_at: "2026-12-16T00:00:00Z",
    revision: 3,
    ...over,
  };
}

function thread(over: Record<string, unknown> = {}) {
  return {
    ...row(),
    summary: "The reporter hits a crash on start.",
    pending_actions: [
      { id: "A1", kind: "comment", payload: { body: "Thanks, try v2." }, status: "proposed" },
      { id: "A2", kind: "label", payload: { labels: ["bug"] }, status: "proposed" },
    ],
    runs: [{ id: "R1", outcome: "drafted", turns: 3, cost_usd: 0.002, finished_at: null, error: null }],
    ...over,
  };
}

const COUNTS = { needs_me: 2, waiting: 1, handled_7d: 5 };

function community(url = "/community", routes = {}) {
  const vogt = fakeVogt({
    "GET /triage/counts": { body: COUNTS },
    "GET /triage/threads": { body: { items: [row()], next_offset: null } },
    "GET /triage/threads/get": { body: thread() },
    ...routes,
  });
  const mounted = mountAt("/community", url, () => <Community />);
  return { vogt, ...mounted };
}

describe("Community", () => {
  it("is a routed place", () => {
    expect(APP_ROUTES).toContain("/community");
  });

  it("lists Needs me first, badged, and never touches the Inbox", async () => {
    const { container, vogt } = community();
    await waitFor(() => expect(container.textContent).toContain("Crash on start"));
    expect(vogt.matching("GET /triage/threads")[0]!.query.get("bucket")).toBe("needs_me");
    const tabs = [...container.querySelectorAll('[role="tab"]')].map((t) => t.textContent);
    expect(tabs.join("|")).toContain("Needs me2");
    expect(tabs.join("|")).toContain("Waiting1");
    expect(tabs.join("|")).toContain("Handled5");
    expect(vogt.calls.filter((c) => c.path.startsWith("/inbox"))).toEqual([]);
  });

  it("asks for the Waiting bucket on its tab", async () => {
    const { container, vogt } = community();
    await waitFor(() => expect(container.textContent).toContain("Crash on start"));
    const waiting = [...container.querySelectorAll<HTMLElement>('[role="tab"]')].find((t) =>
      t.textContent?.startsWith("Waiting"),
    )!;
    fireEvent.click(waiting);
    await waitFor(() =>
      expect(vogt.matching("GET /triage/threads").some((c) => c.query.get("bucket") === "waiting")).toBe(true),
    );
  });

  it("says so when Vogt cannot list threads, rather than showing an empty queue", async () => {
    const { container } = community("/community", {
      "GET /triage/threads": refusal(500, "triage store is locked"),
    });
    await waitFor(() => expect(container.textContent).toContain("triage store is locked"));
    expect(container.textContent).not.toContain("No threads in this queue");
  });

  it("draws reporter text as text, never as HTML", async () => {
    const hostile = '<img src=x onerror="alert(1)"><script>boom()</script>';
    const { container } = community("/community", {
      "GET /triage/threads": { body: { items: [row({ title: hostile, author: hostile })], next_offset: null } },
    });
    await waitFor(() => expect(container.textContent).toContain("<script>boom()</script>"));
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("script")).toBeNull();
  });

  it("opens a thread with its summary, editable reply and action checkboxes", async () => {
    const { container } = community("/community?t=TT-1");
    const area = await waitFor(() => {
      const found = container.querySelector<HTMLTextAreaElement>(".community-reply textarea");
      expect(found).toBeTruthy();
      return found!;
    });
    expect(area.value).toBe("Thanks, try v2.");
    expect(container.textContent).toContain("The reporter hits a crash on start.");
    expect(container.querySelectorAll(".community-action input[type=checkbox]").length).toBe(2);
    expect(proposedBody(thread() as never)).toBe("Thanks, try v2.");
  });

  it("will not act without a typed reason", async () => {
    const { container, vogt } = community("/community?t=TT-1");
    await waitFor(() => expect(container.querySelector(".community-reply textarea")).toBeTruthy());
    const approve = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.startsWith("Approve"),
    )!;
    expect(approve.disabled).toBe(true);
    fireEvent.click(approve);
    expect(vogt.matching("POST /triage/threads/approve")).toEqual([]);
  });

  it("approves with the edit, the chosen actions, the revision and the reason", async () => {
    const { container, vogt } = community("/community?t=TT-1", {
      "POST /triage/threads/approve": { body: thread({ state: "replied", pending_actions: [] }) },
    });
    const area = await waitFor(() => {
      const found = container.querySelector<HTMLTextAreaElement>(".community-reply textarea");
      expect(found).toBeTruthy();
      return found!;
    });
    fireEvent.input(area, { target: { value: "Edited reply" } });
    fireEvent.click(container.querySelectorAll<HTMLInputElement>(".community-action input")[1]!);
    fireEvent.input(container.querySelector<HTMLInputElement>('.community-write input[type="text"]')!, {
      target: { value: "looks right" },
    });
    const approve = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.startsWith("Approve"),
    )!;
    await waitFor(() => expect(approve.disabled).toBe(false));
    fireEvent.click(approve);
    await waitFor(() => expect(vogt.matching("POST /triage/threads/approve")).toHaveLength(1));
    expect(vogt.matching("POST /triage/threads/approve")[0]!.body).toEqual({
      id: "TT-1",
      reason: "looks right",
      expected_revision: 3,
      edited_body: "Edited reply",
      action_ids: ["A1"],
    });
  });

  it("renders a revision conflict as the server worded it", async () => {
    const { container } = community("/community?t=TT-1", {
      "POST /triage/threads/handled": refusal(409, "thread moved: revision is now 4"),
    });
    await waitFor(() => expect(container.querySelector(".community-reply textarea")).toBeTruthy());
    fireEvent.input(container.querySelector<HTMLInputElement>('.community-write input[type="text"]')!, {
      target: { value: "done upstream" },
    });
    const handled = [...container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Mark handled",
    )!;
    await waitFor(() => expect(handled.disabled).toBe(false));
    fireEvent.click(handled);
    await waitFor(() =>
      expect(container.querySelector(".community-write [role=alert]")?.textContent).toContain(
        "revision is now 4",
      ),
    );
  });

  it("links a work item with the reason and revision", async () => {
    const { container, vogt } = community("/community?t=TT-1", {
      "POST /triage/threads/link": { body: row({ linked_work_ref: "WI-9" }) },
    });
    await waitFor(() => expect(container.querySelector(".community-link input")).toBeTruthy());
    fireEvent.input(container.querySelector<HTMLInputElement>('.community-write input[type="text"]')!, {
      target: { value: "tracks the crash" },
    });
    fireEvent.input(container.querySelector<HTMLInputElement>(".community-link input")!, {
      target: { value: "WI-9" },
    });
    const link = [...container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Link work item",
    )!;
    await waitFor(() => expect(link.disabled).toBe(false));
    fireEvent.click(link);
    await waitFor(() => expect(vogt.matching("POST /triage/threads/link")).toHaveLength(1));
    expect(vogt.matching("POST /triage/threads/link")[0]!.body).toEqual({
      id: "TT-1",
      work_ref: "WI-9",
      reason: "tracks the crash",
      expected_revision: 3,
    });
  });
});

describe("the per-project triage toggle", () => {
  const SETTINGS = {
    project_slug: "alpha",
    mode: "off",
    auto_act: false,
    max_turns: 8,
    sandbox_repro: false,
    triage_labels: [],
    revision: 2,
  };

  function projectPage(routes = {}) {
    const vogt = fakeVogt({
      "GET /projects/brief": {
        body: {
          project: { slug: "alpha", name: "Alpha", lifecycle_state: "active", trust_state: "verified" },
          open_work: 0,
          top_backlog: [],
          freshness: { status: "fresh" },
        },
      },
      "GET /triage/settings": { body: SETTINGS },
      ...routes,
    });
    const mounted = mountAt("/projects", "/projects?p=alpha", () => <Projects />);
    return { vogt, ...mounted };
  }

  it("shows the mode and sets it only with a typed reason", async () => {
    const { container, vogt } = projectPage({
      "POST /triage/settings": { body: { ...SETTINGS, mode: "draft", revision: 3 } },
    });
    const draft = await waitFor(() => {
      const found = [...container.querySelectorAll<HTMLElement>('.community-segmented [role="radio"]')].find(
        (b) => b.textContent === "Draft",
      );
      expect(found).toBeTruthy();
      return found!;
    });
    expect(
      container.querySelector('.community-segmented [aria-checked="true"]')?.textContent,
    ).toBe("Off");
    fireEvent.click(draft);
    const apply = [...container.querySelectorAll<HTMLButtonElement>(".community-confirm button")].find(
      (b) => b.textContent === "Apply",
    )!;
    expect(apply.disabled).toBe(true);
    fireEvent.input(container.querySelector<HTMLInputElement>('.community-confirm input[type="text"]')!, {
      target: { value: "try drafts" },
    });
    await waitFor(() => expect(apply.disabled).toBe(false));
    fireEvent.click(apply);
    await waitFor(() => expect(vogt.matching("POST /triage/settings")).toHaveLength(1));
    expect(vogt.matching("POST /triage/settings")[0]!.body).toMatchObject({
      project: "alpha",
      mode: "draft",
      reason: "try drafts",
      expected_revision: 2,
    });
  });

  it("warns that Auto-reply posts publicly", async () => {
    const { container } = projectPage();
    const auto = await waitFor(() => {
      const found = [...container.querySelectorAll<HTMLElement>('.community-segmented [role="radio"]')].find(
        (b) => b.textContent === "Auto-reply",
      );
      expect(found).toBeTruthy();
      return found!;
    });
    fireEvent.click(auto);
    expect(container.querySelector(".community-confirm")?.textContent).toContain("posts publicly");
  });

  it("states that settings are unavailable instead of showing Off", async () => {
    const { container } = projectPage({
      "GET /triage/settings": refusal(403, "needs the read scope"),
    });
    await waitFor(() => expect(container.textContent).toContain("Triage settings are unavailable"));
    expect(container.querySelector(".community-segmented")).toBeNull();
  });
});

describe("the linked-thread chip on a work item", () => {
  const ITEM = workItem({ ref: "WI-1" });

  function detail(routes = {}) {
    const vogt = fakeVogt({
      "GET /work/get": { body: { item: ITEM, comments: [], sessions: [] } },
      ...routes,
    });
    const mounted = mountAt("/w/WI-1", "/w/WI-1", () => <WorkItemDetail itemRef="WI-1" />);
    return { vogt, ...mounted };
  }

  it("asks triage.for_work and links to the Community drawer", async () => {
    const { container, vogt } = detail({
      "GET /triage/by-work": {
        body: { ref: "WI-1", threads: [row({ state: "waiting", bucket: "waiting", linked_work_ref: "WI-1" })] },
      },
    });
    const chip = await waitFor(() => {
      const found = container.querySelector<HTMLAnchorElement>('a[href^="#/community"]');
      expect(found).toBeTruthy();
      return found!;
    });
    expect(chip.textContent).toContain("acme/alpha#12");
    expect(chip.textContent).toContain("waiting");
    expect(chip.getAttribute("href")).toBe("#/community?tab=waiting&t=TT-1");
    expect(vogt.matching("GET /triage/by-work")[0]!.query.get("ref")).toBe("WI-1");
  });

  it("shows no chip when nothing is linked or the read fails", async () => {
    const { container } = detail({ "GET /triage/by-work": refusal(500, "nope") });
    await waitFor(() => expect(container.querySelector(".wid-facts")).toBeTruthy());
    expect(container.querySelector('a[href^="#/community"]')).toBeNull();
  });
});
