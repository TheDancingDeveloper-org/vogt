// PWA non-route UI contract checks with no Python (WI-4662).
// Ports the non-route UI assertions from tests/test_pwa.py (dialogs, header
// grammar, command palette writes/routes, VogtUnavailable absent states,
// one-at-a-time drift resolution, phone-width breakpoints, windowing,
// ENGINE.md readiness checks, and places-shell navigation).
//
// Run from anywhere:
//   node web/scripts/check-pwa-ui.mjs

import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = resolve(here, "../..");
const webSrc = resolve(repo, "web/src");

if (!existsSync(resolve(webSrc, "vogtApi.ts"))) {
  console.log("pwa ui check skipped: web/src/vogtApi.ts absent");
  process.exit(0);
}

const problems = [];
const check = (ok, msg) => {
  if (!ok) problems.push(msg);
};

// A TypeScript file with its comments removed (same reduction as check-route-map.mjs).
function source(path) {
  const text = readFileSync(path, "utf8").replace(/\/\*.*?\*\//gs, "");
  return text
    .split("\n")
    .map((line) => {
      const head = line.split("//")[0];
      const quotes = (head.match(/"/g) ?? []).length;
      const ticks = (head.match(/`/g) ?? []).length;
      return quotes % 2 || ticks % 2 ? line : head;
    })
    .join("\n");
}

// 1. Dialogs: one modal implementation and no browser-native decision surfaces.
{
  const tsxFiles = readdirSync(webSrc)
    .filter((f) => f.endsWith(".tsx"))
    .sort();
  const components = new Map(tsxFiles.map((f) => [f, source(resolve(webSrc, f))]));

  const native = [];
  for (const [name, text] of components) {
    for (const token of ["window.confirm(", "window.alert("]) {
      if (text.includes(token)) native.push(`${name}: ${token}`);
    }
  }
  check(native.length === 0, `PWA components use browser-native dialogs: ${native.join(", ")}`);

  const owners = [...components.entries()]
    .filter(([, text]) => text.includes('role="dialog"'))
    .map(([name]) => name)
    .sort();
  check(
    owners.length === 1 && owners[0] === "Dialog.tsx",
    `modal semantics must stay in Dialog.tsx; found dialog owners: ${owners.join(", ")}`,
  );
}

// 2. Primary surfaces use the shared header grammar.
{
  const foundation = source(resolve(webSrc, "SurfaceHeader.tsx"));
  const slots = [...foundation.matchAll(/data-surface-header-slot="([a-z]+)"/g)].map((m) => m[1]);
  const expectedSlots = ["title", "goto", "honesty", "spacer", "controls", "action", "detail"];
  check(
    JSON.stringify(slots) === JSON.stringify(expectedSlots),
    `SurfaceHeader slots drifted: got ${JSON.stringify(slots)}, expected ${JSON.stringify(expectedSlots)}`,
  );

  for (const name of ["Board", "Backlog", "Inbox", "Sessions"]) {
    const text = source(resolve(webSrc, `${name}.tsx`));
    check(
      text.includes('from "./SurfaceHeader"'),
      `${name} no longer imports the shared primary-surface header`,
    );
    check(
      text.includes("<SurfaceHeader"),
      `${name} no longer renders the shared primary-surface header`,
    );
    check(
      !text.includes("<header"),
      `${name} has reintroduced direct header markup beside the shared grammar`,
    );
  }
}

// 3. Command palette: never writes to Vogt, and reaches every Vogt read surface.
{
  const palette = source(resolve(webSrc, "CommandPalette.tsx"));
  const writes = new Set([
    "createWork",
    "updateWork",
    "transitionWork",
    "commentWork",
    "startSession",
    "stopSession",
    "resolveDrift",
    "importProject",
  ]);
  const imported = new Set();
  for (const m of palette.matchAll(/import \{([^}]*)\} from "\.\/vogtApi";/g)) {
    for (const part of m[1].split(",")) {
      const name = part.trim().replace(/^type\s+/, "");
      if (name) imported.add(name);
    }
  }
  const offenders = [...imported].filter((n) => writes.has(n)).sort();
  check(
    offenders.length === 0,
    `the command palette imports writes (${offenders.join(", ")}); a palette entry that writes is one that invented the reason`,
  );

  for (const route of ["/board", "/backlog", "/projects", "/audit"]) {
    check(palette.includes(route), `the palette cannot reach ${route}`);
  }
}

// 4. Every Vogt surface distinguishes an outage from emptiness and opens no door of its own.
const VOGT_SURFACES = ["Board", "Backlog", "WorkItemDetail", "Projects", "AuditBrowser"];
for (const name of VOGT_SURFACES) {
  const path = resolve(webSrc, `${name}.tsx`);
  if (!existsSync(path)) {
    problems.push(`${name}.tsx is missing`);
    continue;
  }
  const text = source(path);
  check(
    text.includes("VogtUnavailable"),
    `${name} cannot distinguish an outage from an empty answer`,
  );
  check(
    /\.message\b/.test(text),
    `${name} never renders the server's own reason (.message)`,
  );
  check(
    !/\bfetch\(/.test(text),
    `${name} calls fetch directly, bypassing the shared route table`,
  );
}

// 5. Drift is resolved one proposal at a time.
{
  const projects = source(resolve(webSrc, "Projects.tsx"));
  const calls = (projects.match(/\bresolveDrift\s*\(/g) ?? []).length;
  check(
    calls === 1,
    `drift is resolved from ${calls} places in Projects.tsx; expected exactly 1`,
  );
  check(
    !/\bselectAll\b|\bselectedProposals\b/.test(projects),
    "Projects.tsx introduces multi-select over drift proposals (bulk accept)",
  );
}

// 6. Phone-width breakpoints, board list layout, windowing, and places shell.
{
  const css = readFileSync(resolve(webSrc, "styles.css"), "utf8");
  const NARROW_BREAKPOINT = "@media (max-width: 768px)";

  const narrowBlocks = [];
  const re = /@media \(max-width: 768px\)\s*\{/g;
  let match;
  while ((match = re.exec(css)) !== null) {
    let i = match.index + match[0].length;
    let depth = 1;
    while (depth > 0 && i < css.length) {
      if (css[i] === "{") depth += 1;
      else if (css[i] === "}") depth -= 1;
      i += 1;
    }
    narrowBlocks.push(css.slice(match.index + match[0].length, i));
  }
  check(narrowBlocks.length > 0, "styles.css has no phone-width rules at all");
  const narrow = narrowBlocks.join("\n");

  check(
    /\.board-row\s*\{[^}]*display:\s*block/.test(narrow),
    "the board still lays its rows out as grid tracks at phone width",
  );
  check(
    /\.board-headrow\s*\{[^}]*display:\s*none/.test(narrow),
    "the board column head row is still drawn at phone width",
  );
  check(
    narrow.includes("attr(data-state)"),
    "nothing carries attr(data-state) onto board cells at phone width",
  );

  const board = source(resolve(webSrc, "Board.tsx"));
  const backlog = source(resolve(webSrc, "Backlog.tsx"));
  check(
    board.includes("data-state="),
    "styles.css grows the list's headings out of data-state, and Board.tsx no longer sets it",
  );

  // Windowed surfaces use content sizing without a fixed design height.
  check(board.includes("MeasuredWindow"), "Board.tsx missing MeasuredWindow");
  check(board.includes("ResizeObserver"), "Board.tsx missing ResizeObserver");
  check(
    backlog.includes("MeasuredWindow") || backlog.includes("ResizeObserver"),
    "Backlog.tsx missing MeasuredWindow / ResizeObserver",
  );
  check(!css.includes("--board-card-h"), "styles.css must not define --board-card-h");
  check(/--vogt-row-h:\s*40px/.test(css), "styles.css missing --vogt-row-h: 40px");

  // Every Vogt surface has a phone-width pass.
  const prefixes = {
    Board: ".board-",
    Backlog: ".vogt-backlog",
    WorkItemDetail: ".wid-",
    Projects: ".vogt-projects",
    AuditBrowser: ".vab",
  };
  for (const [surface, prefix] of Object.entries(prefixes)) {
    check(
      narrow.includes(prefix),
      `${surface} has no rule at ${NARROW_BREAKPOINT} (missing ${prefix})`,
    );
  }

  // One phone width for the whole shell (768px, nothing narrower).
  const widths = new Set([...css.matchAll(/@media \(max-width:\s*(\d+)px\)/g)].map((m) => m[1]));
  check(widths.has("768"), "the engine's own 768px phone breakpoint has moved");
  const narrower = [...widths].filter((w) => Number(w) < 768).sort();
  check(
    narrower.length === 0,
    `a second phone breakpoint appeared at ${narrower.join(", ")}px; the shell has one (768px)`,
  );

  // Places shell reaches primary actions without a drawer.
  const app = source(resolve(webSrc, "App.tsx"));
  check(app.includes("places-rail"), "App.tsx missing places-rail");
  check(app.includes("phone-bottom-nav"), "App.tsx missing phone-bottom-nav");
  check(!css.includes("drawer-actions"), "styles.css reintroduced drawer-actions");
}

// 7. Every readiness check published by /readyz is named in docs/ENGINE.md.
{
  const apiPath = resolve(repo, "engine/server/src/api.rs");
  const docPath = resolve(repo, "docs/ENGINE.md");
  if (existsSync(apiPath) && existsSync(docPath)) {
    const api = readFileSync(apiPath, "utf8");
    const published = new Set(
      [...api.matchAll(/ReadinessCheck \{\s*name: "([a-z_]+)"/g)].map((m) => m[1]),
    );
    check(published.size > 0, "no ReadinessCheck literals found in engine/server/src/api.rs");
    const doc = readFileSync(docPath, "utf8");
    const missing = [...published].filter((name) => !doc.includes(`\`${name}\``)).sort();
    check(
      missing.length === 0,
      `readiness checks missing from docs/ENGINE.md: ${missing.join(", ")}`,
    );
  }
}

if (problems.length > 0) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log("pwa ui: dialogs, header grammar, palette, absent states, drift, breakpoints, windowing, and readiness checks ok");
