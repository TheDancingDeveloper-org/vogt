import { describe, expect, it } from "vitest";
import { placementParams } from "../WorkItemDetail";

const blank = { cpu: "", memory: "", tmp: "", audit: "" };

describe("placementParams (WI-5002)", () => {
  it("asks for nothing by default", () => {
    expect(placementParams("", "", blank, "")).toEqual({});
  });

  it("sends a node, a profile and capabilities", () => {
    expect(placementParams(" nodeb ", "large", blank, "gpu, docker")).toEqual({
      node: "nodeb",
      resources: { profile: "large" },
      capabilities: ["gpu", "docker"],
    });
  });

  it("sends custom sizes and the audit only for custom", () => {
    const custom = {
      cpu: "12",
      memory: "24Gi",
      tmp: "30Gi",
      audit: "16 free",
    };
    expect(placementParams("nodeb", "custom", custom, "")).toEqual({
      node: "nodeb",
      resources: {
        profile: "custom",
        cpu: "12",
        memory: "24Gi",
        tmp: "30Gi",
        audit: "16 free",
      },
    });
    expect(placementParams("", "small", custom, "")).toEqual({
      resources: { profile: "small" },
    });
  });
});
