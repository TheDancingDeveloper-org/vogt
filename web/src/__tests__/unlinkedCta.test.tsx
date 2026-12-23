// An unlinked project (no forge link) is an ordinary work surface: Vogt is
// the system of record for its native items, so the Backlog and Board list
// them and show no link-or-publish prompt (WI-6164).

import { describe, expect, it } from "vitest";
import { waitFor } from "@solidjs/testing-library";
import Backlog from "../Backlog";
import { fakeVogt, freshness, mountAt, rankedEntry } from "./harness";

function mountBacklog(url = "/backlog?project=folder") {
  return mountAt("/backlog", url, () => <Backlog />);
}

describe("WI-6164 — an unlinked project lists its items with no link prompt", () => {
  it("the Backlog lists an unlinked project's items and shows no CTA", async () => {
    fakeVogt({
      "GET /backlog": {
        body: {
          items: [rankedEntry()],
          total_considered: 1,
          declared: 1,
          observed: 0,
          link_state: "unlinked",
          excluded_unlinked: 0,
          scope: "folder",
          freshness: freshness(),
        },
      },
    });
    const { container } = mountBacklog();
    await waitFor(() => {
      expect(container.querySelector(".vogt-backlog-row")).toBeTruthy();
    });
    expect(container.textContent).not.toContain("not linked to a forge");
    expect(container.textContent).not.toContain("forge publish");
  });
});
