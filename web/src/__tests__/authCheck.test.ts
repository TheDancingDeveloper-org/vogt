import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ApiError,
  authRejectionDiagnosis,
  setBase,
  setToken,
  validateCredentials,
} from "../api";

afterEach(() => {
  setBase("");
  setToken("");
  vi.unstubAllGlobals();
});

describe("cheap authenticated startup check", () => {
  it("does not read operational status when auth check succeeds", async () => {
    const requests: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      requests.push(url);
      return new Response(JSON.stringify({
        ok: true,
        version: "test",
        storage: { state_dir: "/state", workspace_root: "/workspace" },
      }));
    }));

    const result = await validateCredentials("candidate", "https://engine.test");

    expect(result.ok).toBe(true);
    expect(requests).toEqual(["https://engine.test/api/auth/check"]);
  });

  it("falls back to status once for an older engine", async () => {
    const requests: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      requests.push(url);
      if (url.endsWith("/api/auth/check")) return new Response("missing", { status: 404 });
      return new Response(JSON.stringify({
        version: "legacy",
        storage: { state_dir: "/state", workspace_root: "/workspace" },
      }));
    }));

    const result = await validateCredentials("candidate", "https://engine.test");

    expect(result.version).toBe("legacy");
    expect(requests).toEqual([
      "https://engine.test/api/auth/check",
      "https://engine.test/api/status",
    ]);
  });
});

describe("authRejectionDiagnosis (WI-5135)", () => {
  const refused = (body: unknown) => new ApiError(401, JSON.stringify(body));

  it("reads the engine's diagnosis beside error", () => {
    expect(
      authRejectionDiagnosis(
        refused({
          error: "unauthorized: the bearer token is not valid here",
          reason_code: "revoked",
          revoked_at: "2026-12-03T21:00:00.000000+00:00",
          diagnosis: "Token revoked at 2026-12-03T21:00:00.000000+00:00",
        }),
      ),
    ).toBe("Token revoked at 2026-12-03T21:00:00.000000+00:00");
  });

  it("reads the core's nested diagnosis, and composes one from the fields", () => {
    expect(
      authRejectionDiagnosis(
        refused({
          error: {
            code: "unauthenticated",
            message: "the presented token is not valid",
            reason_code: "expired",
            expires_at: "2026-12-01T00:00:00.000000+00:00",
          },
        }),
      ),
    ).toBe("Token expired at 2026-12-01T00:00:00.000000+00:00");
    expect(authRejectionDiagnosis(refused({ reason_code: "unknown_token" }))).toBe(
      "Unknown token",
    );
  });

  it("is null for a refusal without a reason, a non-401, or a non-JSON body", () => {
    expect(authRejectionDiagnosis(refused({ error: "no" }))).toBeNull();
    expect(
      authRejectionDiagnosis(new ApiError(403, JSON.stringify({ reason_code: "revoked" }))),
    ).toBeNull();
    expect(authRejectionDiagnosis(new ApiError(401, "nope"))).toBeNull();
    expect(authRejectionDiagnosis(new Error("x"))).toBeNull();
  });
});
