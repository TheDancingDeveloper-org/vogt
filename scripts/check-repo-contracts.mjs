// Repo, mobile, bundle, voice, public-delivery, release-workflow, and
// session-image static contract checks with no Python (WI-4662).
//
// Ports the static assertions from:
//   - tests/test_bundle_budget.py
//   - tests/test_mobile_identity.py
//   - tests/test_voice_capabilities.py (against Rust-owned tests/fixtures/registry.json)
//   - tests/test_public_delivery.py
//   - tests/test_release_workflow.py
//   - tests/test_session_image_codex.py
//
// Run from anywhere:
//   node scripts/check-repo-contracts.mjs

import { accessSync, constants, existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const root = resolve(here, "..");
const read = (rel) => readFileSync(join(root, rel), "utf8");
const exists = (rel) => existsSync(join(root, rel));
const withoutComments = (text) =>
  text
    .split("\n")
    .filter((l) => !l.trimStart().startsWith("#"))
    .join("\n");
const count = (text, needle) => text.split(needle).length - 1;

function walkFiles(dir) {
  const out = [];
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir).sort()) {
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) out.push(...walkFiles(full));
    else if (st.isFile()) out.push(full);
  }
  return out;
}

const failures = [];
const check = (ok, msg) => {
  if (!ok) failures.push(msg);
};

// --- 1. Bundle budget startup roots (tests/test_bundle_budget.py) ---
if (exists("web/src/index.tsx") && exists("scripts/check_bundle.py")) {
  const indexSrc = read("web/src/index.tsx");
  const inIndex = new Set([...indexSrc.matchAll(/import\("\.\/(\w+)"\)/g)].map((m) => m[1]));
  check(inIndex.size > 0, "web/src/index.tsx has no startup dynamic imports");

  const bundlePy = read("scripts/check_bundle.py");
  const m = bundlePy.match(/STARTUP_DYNAMIC\s*(?::[^=]+)?=\s*\(([\s\S]*?)\)/);
  check(Boolean(m), "scripts/check_bundle.py missing STARTUP_DYNAMIC tuple");
  if (m) {
    const listed = new Set([...m[1].matchAll(/["'](\w+)["']/g)].map((x) => x[1]));
    const a = [...inIndex].sort().join(",");
    const b = [...listed].sort().join(",");
    check(
      a === b,
      `check_bundle.py STARTUP_DYNAMIC drifted from web/src/index.tsx (index=[${a}] vs budget=[${b}])`,
    );
  }
}

// --- 2. Mobile identity & Android shell (tests/test_mobile_identity.py) ---
{
  const servicesReal = "mobile/android/app/google-services.json";
  const servicesExample = "mobile/android/app/google-services.json.example";
  const servicesPath = exists(servicesReal) ? servicesReal : servicesExample;
  if (exists(servicesPath)) {
    const APP_ID_VAR = "VOGT_ANDROID_APP_ID";
    const DEFAULT_APP_ID = "com.thedancingdeveloper.vogt";
    const BROKER_MARKERS = ["INFISICAL", "infisical", "fetch_infisical"];

    const gradle = read("mobile/android/app/build.gradle");
    const capacitor = read("mobile/capacitor.config.ts");

    check(gradle.includes(APP_ID_VAR), `build.gradle does not read ${APP_ID_VAR}`);
    check(capacitor.includes(APP_ID_VAR), `capacitor.config.ts does not read ${APP_ID_VAR}`);

    const gradleDef = gradle.match(/getenv\('VOGT_ANDROID_APP_ID'\)\s*\?:\s*'([^']+)'/);
    const capDef = capacitor.match(/process\.env\.VOGT_ANDROID_APP_ID\s*\|\|\s*"([^"]+)"/);
    check(Boolean(gradleDef), "gradle fallback application id not found");
    check(Boolean(capDef), "capacitor fallback application id not found");
    if (gradleDef && capDef) {
      check(
        gradleDef[1] === DEFAULT_APP_ID && capDef[1] === DEFAULT_APP_ID,
        `fallback app ids disagree: gradle=${gradleDef[1]} capacitor=${capDef[1]}`,
      );
    }

    const manifest = JSON.parse(read(servicesPath));
    const packages = new Set(
      (manifest.client ?? []).map((c) => c.client_info?.android_client_info?.package_name),
    );
    check(packages.has(DEFAULT_APP_ID), "prod has no Firebase client entry");

    const wfDir = join(root, ".github/workflows");
    const ciAppIds = new Set();
    if (existsSync(wfDir)) {
      for (const file of readdirSync(wfDir).filter((f) => f.endsWith(".yml")).sort()) {
        const text = readFileSync(join(wfDir, file), "utf8");
        for (const m of text.matchAll(/VOGT_ANDROID_APP_ID:\s*"([^"\s]+)"/g)) ciAppIds.add(m[1]);
        for (const m of text.matchAll(/VOGT_ANDROID_APP_ID:\s*'([^'\s]+)'/g)) ciAppIds.add(m[1]);
        for (const m of text.matchAll(/VOGT_ANDROID_APP_ID:\s*([A-Za-z][\w.]*)\s*$/gm))
          ciAppIds.add(m[1]);
      }
    }
    check(ciAppIds.size > 0, "no workflow job sets VOGT_ANDROID_APP_ID");
    check(
      !(ciAppIds.size === 1 && ciAppIds.has(DEFAULT_APP_ID)),
      "every APK CI builds carries the prod application id",
    );
    for (const appId of ciAppIds) {
      check(
        packages.has(appId),
        `CI builds APK as ${appId}, which has no client entry in ${servicesPath}`,
      );
    }

    if (exists(".github/workflows/ci.yml")) {
      const ci = read(".github/workflows/ci.yml");
      check(ci.includes("secrets.VOGT_FIREBASE_DEV_JSON"), "ci.yml missing VOGT_FIREBASE_DEV_JSON");
      check(
        ci.includes("VOGT_ANDROID_EXPECTED_PACKAGE: com.thedancingdeveloper.vogt.dev"),
        "ci.yml missing dev expected package",
      );
      check(ci.includes("scripts/write_firebase_config.sh"), "ci.yml missing write_firebase_config.sh");
      check(count(ci, "remove Firebase config") === 1, "ci.yml must remove Firebase config once");
      for (const m of BROKER_MARKERS) check(!ci.includes(m), `ci.yml contains broker marker ${m}`);
    }

    if (exists(".github/workflows/release.yml")) {
      const rel = read(".github/workflows/release.yml");
      check(rel.includes("secrets.VOGT_FIREBASE_PROD_JSON"), "release.yml missing VOGT_FIREBASE_PROD_JSON");
      check(
        rel.includes("VOGT_ANDROID_EXPECTED_PACKAGE: com.thedancingdeveloper.vogt"),
        "release.yml missing prod expected package",
      );
      check(rel.includes("scripts/write_firebase_config.sh"), "release.yml missing write_firebase_config.sh");
      check(count(rel, "remove Firebase config") === 1, "release.yml must remove Firebase config once");
      for (const s of [
        "VOGT_ANDROID_KEYSTORE_B64",
        "VOGT_ANDROID_KEYSTORE_PASSWORD",
        "VOGT_ANDROID_KEY_ALIAS",
        "VOGT_ANDROID_KEY_PASSWORD",
      ]) {
        check(rel.includes(`secrets.${s}`), `release.yml missing secrets.${s}`);
      }
      for (const m of BROKER_MARKERS) check(!rel.includes(m), `release.yml contains broker marker ${m}`);
    }

    if (exists(".github/workflows/release-mobile.yml")) {
      const wf = read(".github/workflows/release-mobile.yml");
      for (const needle of [
        "tags: ['v*']",
        "runs-on: [self-hosted]",
        "./gradlew bundleRelease",
        "--track internal",
        "PACKAGE_NAME: com.thedancingdeveloper.vogt",
        "vars.VOGT_PLAY_PUBLISH == 'true'",
        "vars.VOGT_PLAY_PUBLISH != 'true'",
        "secrets.VOGT_PLAY_SERVICE_ACCOUNT_JSON",
        "secrets.VOGT_FIREBASE_PROD_JSON",
        "VOGT_ANDROID_EXPECTED_PACKAGE: com.thedancingdeveloper.vogt",
        "scripts/write_firebase_config.sh",
      ]) {
        check(wf.includes(needle), `release-mobile.yml missing ${needle}`);
      }
      check(!wf.includes("runs-on: ubuntu-latest"), "release-mobile.yml must not use ubuntu-latest");
      check(!wf.includes(`${APP_ID_VAR}:`), "release-mobile.yml must not pin VOGT_ANDROID_APP_ID");
      check(count(wf, "remove Firebase config") === 1, "release-mobile.yml must remove Firebase config once");
      for (const m of BROKER_MARKERS) check(!wf.includes(m), `release-mobile.yml contains broker marker ${m}`);
    }

    if (exists("scripts/write_firebase_config.sh")) {
      const script = read("scripts/write_firebase_config.sh");
      check(script.includes('printf \'%s\' "$VOGT_FIREBASE_JSON" >"$temp_output"'), "write_firebase_config.sh printf contract");
      check(script.includes("json.loads"), "write_firebase_config.sh missing json validation");
      check(script.includes("VOGT_ANDROID_EXPECTED_PACKAGE"), "write_firebase_config.sh missing expected package check");
      check(script.includes('mv -- "$temp_output" "$VOGT_FIREBASE_OUTPUT"'), "write_firebase_config.sh missing atomic mv");
    }

    check(gradle.includes(`namespace "${DEFAULT_APP_ID}"`), "build.gradle namespace mismatch");

    if (exists("web/src/styles.css")) {
      const css = read("web/src/styles.css");
      for (const selector of [".terminal-host", ".terminal-host .xterm-screen"]) {
        const re = new RegExp(`\\n${selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")} \\{`, "g");
        let block = null;
        let match;
        while ((match = re.exec(css)) !== null) {
          if (css[match.index - 1] !== ",") {
            block = css.slice(match.index + 1, css.indexOf("}", match.index + match[0].length));
            break;
          }
        }
        check(block !== null, `styles.css missing rule for ${selector}`);
        if (block !== null) {
          check(/touch-action:\s*none/.test(block), `${selector} missing touch-action: none`);
          check(!block.includes("pinch-zoom"), `${selector} must not include pinch-zoom`);
        }
      }
    }

    check(!capacitor.includes("zoomEnabled: true"), "capacitor.config.ts must not enable zoom");
    check(count(capacitor, "zoomEnabled: false") === 2, "capacitor.config.ts must set zoomEnabled: false twice");

    check(gradle.includes("VOGT_ANDROID_APP_NAME") && capacitor.includes("VOGT_ANDROID_APP_NAME"), "missing VOGT_ANDROID_APP_NAME");
    check(gradle.includes("VOGT_ANDROID_APP_ICON"), "build.gradle missing VOGT_ANDROID_APP_ICON");
    if (exists(".github/workflows/release-mobile-dev.yml")) {
      const devWf = read(".github/workflows/release-mobile-dev.yml");
      const names = new Set([...devWf.matchAll(/VOGT_ANDROID_APP_NAME:\s*"?([^"\n]+?)"?\s*$/gm)].map((m) => m[1]));
      check(names.size > 0 && !(names.size === 1 && names.has("Vogt")), "release-mobile-dev.yml builds under prod label");
      check(/VOGT_ANDROID_APP_ICON:\s*dev\s*$/m.test(devWf), "release-mobile-dev.yml must set VOGT_ANDROID_APP_ICON: dev");
    }
    const stringsPath = "mobile/android/app/src/main/res/values/strings.xml";
    if (exists(stringsPath)) {
      const strings = read(stringsPath);
      check(!strings.includes('name="app_name"'), "strings.xml must not statically declare app_name");
      check(!strings.includes('name="title_activity_main"'), "strings.xml must not statically declare title_activity_main");
    }
  }
}

// --- 3. Voice capability matrix (tests/test_voice_capabilities.py) ---
if (exists("tests/fixtures/registry.json") && exists("docs/ENGINE.md")) {
  const manifest = JSON.parse(read("tests/fixtures/registry.json"));
  const byName = new Map(manifest.operations.map((op) => [op.name, op]));
  const doc = read("docs/ENGINE.md");
  const rows = [...doc.matchAll(/^\| `([^`]+)` \| (Voice-readable|Confirmation-gated|Operator-only) \|/gm)].map(
    (m) => [m[1], m[2]],
  );
  const rowNames = new Set(rows.map(([n]) => n));
  check(rows.length > 0, "docs/ENGINE.md voice matrix has no rows");
  check(rows.length === rowNames.size, "docs/ENGINE.md voice matrix has duplicate operation names");

  const rowMap = new Map(rows);
  for (const [name, classification] of rows) {
    const op = byName.get(name);
    if (!op || classification === "Operator-only") continue;
    check(op.transports.includes("mcp"), `voice op ${name} missing mcp transport`);
    check(
      Boolean(op.mutating) === (classification === "Confirmation-gated"),
      `voice op ${name} mutating=${op.mutating} disagrees with ${classification}`,
    );
    check(op.scope !== "admin", `voice op ${name} must not have admin scope`);
  }

  if (exists("engine/server/src/vogt_tools.rs")) {
    const tools = read("engine/server/src/vogt_tools.rs");
    const parseConst = (name) => {
      const m = tools.match(new RegExp(`pub const ${name}: &\\[&str\\] = &\\[([\\s\\S]*?)\\];`));
      check(Boolean(m), `vogt_tools.rs missing ${name}`);
      return new Set(m ? [...m[1].matchAll(/"([^"]+)"/g)].map((x) => x[1]) : []);
    };
    const reads = parseConst("CURATED_READS");
    const writes = parseConst("CURATED_WRITES");
    const expectedReads = new Set(rows.filter(([, c]) => c === "Voice-readable").map(([n]) => n));
    const expectedWrites = new Set(rows.filter(([, c]) => c === "Confirmation-gated").map(([n]) => n));
    check(
      [...reads].sort().join(",") === [...expectedReads].sort().join(","),
      "CURATED_READS in vogt_tools.rs disagrees with docs/ENGINE.md Voice-readable rows",
    );
    check(
      [...writes].sort().join(",") === [...expectedWrites].sort().join(","),
      "CURATED_WRITES in vogt_tools.rs disagrees with docs/ENGINE.md Confirmation-gated rows",
    );
    for (const r of reads) check(!writes.has(r), `vogt_tools.rs op ${r} is in both CURATED_READS and CURATED_WRITES`);
    for (const name of ["session.sweep", "session.digest", "session.last_reply", "session.screen"]) {
      check(rowMap.get(name) === "Voice-readable", `${name} must be Voice-readable`);
      check(reads.has(name), `${name} must be in CURATED_READS`);
    }
  }
}

// --- 4. Public delivery & compose contracts (tests/test_public_delivery.py) ---
if (exists("deploy/vogt.compose.yml") && exists("deploy/stack.compose.yml")) {
  const ESTATE_MARKERS = [
    "mydevenv2",
    "tailscale",
    "infisical",
    "komodo",
    "cadastre",
    "theclawbay",
    "indexarr",
    "winrarhost",
    "sprooty.com",
    "100.92",
    "/mnt/",
  ];

  const pubComposeRaw = read("deploy/vogt.compose.yml");
  const pubCompose = withoutComments(pubComposeRaw);
  const buildOverlay = withoutComments(read("deploy/vogt.build.yml"));
  const engineOverlay = withoutComments(read("deploy/engine.overlay.yml"));
  const stackComposeRaw = read("deploy/stack.compose.yml");
  const stackCompose = withoutComments(stackComposeRaw);
  const pubEnv = read("deploy/.env.example");

  // Single self-contained core service
  check(/^services:\n  vogt:\n/m.test(pubComposeRaw), "vogt.compose.yml missing services.vogt");
  check(pubComposeRaw.includes("vogt-data:/var/lib/vogt"), "vogt.compose.yml missing vogt-data volume");
  for (const m of ["cadastre", "mydevenv2", "theclawbay", "tailscale", "infisical"]) {
    check(!pubCompose.toLowerCase().includes(m), `vogt.compose.yml leaks ${m}`);
  }
  check(!pubCompose.includes("build:"), "vogt.compose.yml must not have build:");
  check(pubCompose.includes("image:"), "vogt.compose.yml must have image:");
  check(buildOverlay.includes("dockerfile: Dockerfile"), "vogt.build.yml missing dockerfile: Dockerfile");
  check(!buildOverlay.includes("healthcheck:") && !buildOverlay.includes("volumes:"), "vogt.build.yml must only state differences");

  // Command survives compose parsing
  check(!/^\s*command:\s*[>|]/m.test(pubComposeRaw), "vogt.compose.yml command must not be block scalar");
  const cmdBlock = pubComposeRaw.match(/^    command:\n((?:      - .+\n)+)/m);
  check(Boolean(cmdBlock), "vogt.compose.yml command must be a YAML sequence");
  if (cmdBlock) {
    check(cmdBlock[1].includes("vogt init"), "vogt.compose.yml command missing vogt init");
    check(cmdBlock[1].includes("vogt serve --host 0.0.0.0 --port 8000"), "vogt.compose.yml command missing vogt serve");
  }

  // Healthcheck, lifecycle, env, loopback, import_root
  check(pubCompose.includes("/health/ready"), "vogt.compose.yml missing /health/ready");
  for (const bad of ["initialize", "Authorization", "protocolVersion"]) {
    check(!pubCompose.includes(bad), `vogt.compose.yml healthcheck should not mention ${bad}`);
  }
  for (const lc of ["/usr/local/bin/vogt-lifecycle", "VOGT_LIFECYCLE_STATE_DIR", "VOGT_LIFECYCLE_HEALTHCHECK_URL"]) {
    check(pubCompose.includes(lc), `vogt.compose.yml missing ${lc}`);
  }
  const requiredVars = new Set([...pubCompose.matchAll(/\$\{([A-Z_]+):\?/g)].map((m) => m[1]));
  check(requiredVars.size === 1 && requiredVars.has("VOGT_PUBLIC_URL"), `vogt.compose.yml required vars must be only VOGT_PUBLIC_URL, got ${[...requiredVars]}`);
  check(pubEnv.includes("VOGT_PUBLIC_URL=") && pubEnv.includes("VOGT_PORT="), "deploy/.env.example missing VOGT_PUBLIC_URL or VOGT_PORT");
  check(pubCompose.includes("${VOGT_BIND_IP:-127.0.0.1}:"), "vogt.compose.yml must bind to loopback by default");
  check(!pubCompose.includes("VOGT_IMPORT_ROOT"), "vogt.compose.yml must not set VOGT_IMPORT_ROOT");

  // Dockerfile & .dockerignore
  if (exists("Dockerfile")) {
    const df = withoutComments(read("Dockerfile")).toLowerCase();
    for (const bad of ["ghcr.io/thedancingdeveloper-org", "cadastre", "theclawbay", "mydevenv2", "engine", "web", "mobile"]) {
      check(!df.includes(bad), `root Dockerfile mentions ${bad}`);
    }
  }
  if (exists("engine/Dockerfile")) {
    const edf = read("engine/Dockerfile");
    check(!/^\s*VOLUME\s+\[?\s*"?\/home\/sprooty\/Working/m.test(edf), "engine/Dockerfile must not declare anonymous VOLUME at /home/sprooty/Working");
  }
  if (exists(".dockerignore")) {
    const lines = read(".dockerignore")
      .split("\n")
      .map((l) => l.trim())
      .filter((l) => l && !l.startsWith("#"));
    check(lines[0] === "*", ".dockerignore must start with *");
    check(lines.slice(1).every((l) => l.startsWith("!")), ".dockerignore must be an allow-list");
    check(lines.includes("!vogt-lifecycle.sh"), ".dockerignore must re-include !vogt-lifecycle.sh");
  }

  // Engine overlay & stack.compose.yml
  for (const needle of [
    "engine:",
    "dockerfile: engine/Dockerfile",
    "INSTALL_AI_CLIENTS:",
    "CODEX_VERSION:",
    'VOGT_CORE_URL: "http://vogt:8000"',
    "VOGT_CORE_TOKEN_FILE:",
  ]) {
    check(engineOverlay.includes(needle), `engine.overlay.yml missing ${needle}`);
  }
  check(!engineOverlay.includes("CORE_IMAGE"), "engine.overlay.yml must not reference CORE_IMAGE");
  check(/ENGINE_TOKEN:\s*"\$\{ENGINE_TOKEN:-\}"/.test(engineOverlay), "engine.overlay.yml ENGINE_TOKEN must default empty");
  for (const v of [
    "ENGINE_ASSISTANT_BASE_URL",
    "ENGINE_ASSISTANT_API_KEY",
    "ENGINE_ASSISTANT_MODEL",
    "ENGINE_ASSISTANT_PROFILES_JSON",
    "ENGINE_ASSISTANT_DEFAULT_PROFILE",
  ]) {
    check(new RegExp(`${v}:\\s*"\\$\\{${v}:-\\}"`).test(engineOverlay), `engine.overlay.yml missing ${v}`);
  }

  for (const [name, text] of [
    ["deploy/engine.overlay.yml", engineOverlay],
    ["deploy/stack.compose.yml", stackCompose],
  ]) {
    check(text.includes("${ENGINE_BIND:-127.0.0.1}:"), `${name} must bind engine to loopback by default`);
    check(text.includes('ENGINE_BIND: "0.0.0.0:8910"'), `${name} must set ENGINE_BIND: "0.0.0.0:8910"`);
    const lowered = text.toLowerCase();
    for (const marker of ESTATE_MARKERS) {
      check(!lowered.includes(marker.toLowerCase()), `${name} leaks estate marker ${marker}`);
    }
    const volBlocks = [...text.matchAll(/^    volumes:\n((?:      - .+\n)+)/gm)];
    check(volBlocks.length > 0, `${name} must mount named volumes`);
    for (const vb of volBlocks) {
      for (const line of vb[1].split("\n").filter(Boolean)) {
        const src = line.trim().replace(/^-\s*/, "").replace(/^["']|["']$/g, "").split(":")[0];
        check(!/^[/.~$]/.test(src), `${name} has host-path bind mount ${src}`);
      }
    }
    check(/^volumes:\n(?:  .+\n)*  engine-home:/m.test(text), `${name} missing top-level engine-home volume`);
    check(!text.includes(":/run/vogt/hooks"), `${name} must not mount /run/vogt/hooks`);
  }

  // Stack compose AIO + FCM file secret + voice sidecar
  check(!stackCompose.includes("build:"), "stack.compose.yml must not have build:");
  for (const needle of [
    "${VOGT_STACK_IMAGE:-",
    'VOGT_CORE_URL: "http://127.0.0.1:8000"',
    'VOGT_FRONTED: "true"',
    "VOGT_CORE_TOKEN_FILE:",
    "VOGT_BOOTSTRAP_CORE_TOKEN_FILE:",
    'ENGINE_FCM_SERVICE_ACCOUNT_FILE: "${ENGINE_FCM_SERVICE_ACCOUNT_FILE:-}"',
    "- fcm_service_account",
    "http://voice:8000/v1",
  ]) {
    check(stackCompose.includes(needle), `stack.compose.yml missing ${needle}`);
  }
  check(!/^\s*ENGINE_FCM_SERVICE_ACCOUNT_JSON\s*:/m.test(stackCompose), "stack.compose.yml must never set inline ENGINE_FCM_SERVICE_ACCOUNT_JSON");
  check(/^  fcm_service_account:\n    file: \.\/fcm-service-account\.json/m.test(stackCompose), "stack.compose.yml missing fcm_service_account file secret");

  const svcBlock = stackCompose.match(/^services:\n([\s\S]*?)(?=^\S)/m);
  check(Boolean(svcBlock), "stack.compose.yml missing services block");
  if (svcBlock) {
    const svcs = [...svcBlock[1].matchAll(/^  ([a-z][a-z0-9-]*):$/gm)].map((m) => m[1]);
    check(JSON.stringify(svcs) === JSON.stringify(["vogt", "voice"]), `stack.compose.yml services drifted: ${JSON.stringify(svcs)}`);
  }

  const voiceBlock = stackCompose.match(/^  voice:\n([\s\S]*?)(?=^  [a-z]|^volumes:|^secrets:|(?![\s\S]))/m);
  check(Boolean(voiceBlock), "stack.compose.yml missing voice service block");
  if (voiceBlock) {
    check(!voiceBlock[1].includes("build:"), "voice service must not have build:");
    check(!voiceBlock[1].includes("ports:"), "voice sidecar must not publish ports");
    check(voiceBlock[1].includes("${VOGT_VOICE_IMAGE:-"), "voice service missing VOGT_VOICE_IMAGE");
  }
  check(/^    profiles:\s*\["voice"\]/m.test(stackCompose), "voice service must sit behind profile [\"voice\"]");
  check(/ENGINE_ASSISTANT_TTS_FORMAT:\s*"\$\{ENGINE_ASSISTANT_TTS_FORMAT:-wav\}"/.test(stackCompose), "stack.compose.yml must default TTS format to wav");
  if (exists("deploy/stack.env.example")) {
    check(/^COMPOSE_PROFILES=voice\b/m.test(read("deploy/stack.env.example")), "deploy/stack.env.example must enable COMPOSE_PROFILES=voice");
  }

  // No mutable voice image tags under deploy/
  for (const file of walkFiles(join(root, "deploy")).filter((f) => f.endsWith(".yml") || f.endsWith(".example"))) {
    const text = readFileSync(file, "utf8");
    for (const marker of ["speaches", "openedai-speech", "latest-cpu"]) {
      check(!text.includes(marker), `${relative(root, file)} names mutable voice image marker ${marker}`);
    }
  }
  for (const rel of ["deploy/stack.compose.yml", "deploy/stack.env.example"]) {
    if (!exists(rel)) continue;
    for (const m of read(rel).matchAll(/vogt-voice[:@][^\s"}]+/g)) {
      const ref = m[0];
      check(!ref.endsWith(":latest") && !ref.endsWith(":dev"), `${rel} pins voice to moving tag ${ref}`);
      check(/vogt-voice:\d+\.\d+\.\d+/.test(ref) || ref.includes("@sha256:"), `${rel} must pin voice to version or digest: ${ref}`);
    }
  }

  // Custom stack example & all deploy/examples/ estate-clean
  const exFiles = walkFiles(join(root, "deploy/examples"));
  check(exFiles.length > 0, "no files found under deploy/examples/");
  for (const file of exFiles) {
    const lowered = readFileSync(file, "utf8").toLowerCase();
    for (const marker of ESTATE_MARKERS) {
      check(!lowered.includes(marker.toLowerCase()), `${relative(root, file)} leaks estate marker ${marker}`);
    }
  }
  const exHook = join(root, "deploy/examples/custom-stack/hooks/pre-start.d/10-example.sh");
  if (existsSync(exHook)) {
    try {
      accessSync(exHook, constants.X_OK);
    } catch {
      failures.push("deploy/examples/custom-stack/hooks/pre-start.d/10-example.sh must be executable");
    }
    check(readFileSync(exHook, "utf8").startsWith("#!"), "custom-stack example hook missing shebang");
  }

  // Public base images pullability check
  if (exists("scripts/check_public_bases.sh") && exists(".github/workflows/mirror-base-images.yml")) {
    const body = read("scripts/check_public_bases.sh");
    for (const df of ["engine/Dockerfile", "engine/Dockerfile.pod", "voice/Dockerfile", "Dockerfile"]) {
      check(body.includes(df), `scripts/check_public_bases.sh missing ${df}`);
    }
    check(body.includes("vogt|vogt-stack"), "scripts/check_public_bases.sh missing vogt|vogt-stack exclusion");
    const wf = read(".github/workflows/mirror-base-images.yml");
    check(wf.includes("scripts/check_public_bases.sh"), "mirror-base-images.yml missing scripts/check_public_bases.sh");
  }
}

// --- 5. Release workflow contracts (tests/test_release_workflow.py) ---
if (exists(".github/workflows/release.yml") && exists(".github/workflows/build.yml")) {
  const rel = read(".github/workflows/release.yml");
  const build = read(".github/workflows/build.yml");
  check(!rel.includes("docker/build-push-action"), "release.yml must not build images");
  check(!rel.includes("VOGT_PRODUCT_VERSION="), "release.yml must not set VOGT_PRODUCT_VERSION");
  check(!rel.includes("cosign") && !rel.includes("sigstore"), "release.yml must not sign images");
  check(rel.includes("BUILD_TAG_PREFIX: sha-"), "release.yml missing BUILD_TAG_PREFIX: sha-");
  check(rel.includes('BUILD_TAG_SHA_LENGTH: "7"'), 'release.yml missing BUILD_TAG_SHA_LENGTH: "7"');
  check(count(build, "type=sha,enable=${{ github.ref == 'refs/heads/main' }}") === 4, "build.yml must have 4 sha-tag metadata entries");
  for (const img of ["IMAGE", "STACK_IMAGE", "STACK_WORKBENCH_IMAGE", "VOICE_IMAGE"]) {
    const rm = rel.match(new RegExp(`^  ${img}: (\\S+)$`, "m"));
    const bm = build.match(new RegExp(`^  ${img}: (\\S+)$`, "m"));
    check(Boolean(rm && bm && rm[1] === bm[1]), `release.yml and build.yml disagree on ${img}`);
  }
  if (exists(".github/workflows/release-dry-run.yml")) {
    const dry = withoutComments(read(".github/workflows/release-dry-run.yml"));
    for (const forbidden of [
      "secrets.",
      "docker/login-action",
      "packages: write",
      "id-token",
      "cosign",
      "docker/build-push-action",
      "docker push",
      "--push",
      "imagetools create",
    ]) {
      check(!dry.includes(forbidden), `release-dry-run.yml must not contain ${forbidden}`);
    }
  }
}

// --- 6. Session image Codex/Go/graft/cargo-deny pins (tests/test_session_image_codex.py) ---
if (exists("engine/Dockerfile.pod")) {
  const df = read("engine/Dockerfile.pod");
  check(!df.includes("@openai/codex"), "Dockerfile.pod must not install @openai/codex");
  check(!df.toLowerCase().includes("klaudia"), "Dockerfile.pod must not mention klaudia");
  for (const needle of [
    "COPY agent-versions.env /usr/local/share/vogt/agent-versions.env",
    "fork-${VOGT_CODEX_SHA}/${asset}",
    'echo "$codex_sum  /tmp/${target}/codex" | sha256sum -c -',
    "deploy/codex-full-access.sh /usr/local/bin/codex",
    "deploy/driven-session-codex-requirements.toml /etc/codex/requirements.toml",
    ". /usr/local/share/vogt/agent-versions.env",
    '"@anthropic-ai/claude-code@${claude_code_version}"',
    '"opencode-ai@${opencode_version}"',
    "/usr/local/bin/claude --version",
    "/usr/local/bin/opencode --version",
    "deploy/policy-hook.sh /usr/local/bin/vogt-policy-hook",
    "GOPATH=/cache/go",
    "GOMAXPROCS=2",
    "GOTOOLCHAIN=local",
    "ARG GRAFT_VERSION=",
    "/usr/local/bin/g grep --help >/dev/null",
    "COPY --chmod=0755 deploy/git-askpass.sh /usr/local/bin/vogt-git-askpass",
    "COPY --chmod=0755 deploy/git-forgejo.sh /usr/local/bin/git-forgejo",
    "ARG CARGO_DENY_VERSION=",
  ]) {
    check(df.includes(needle), `engine/Dockerfile.pod missing ${needle}`);
  }
  if (exists("engine/deploy/driven-session-codex-requirements.toml")) {
    const req = read("engine/deploy/driven-session-codex-requirements.toml");
    check(req.includes("[features]\nhooks = true"), "driven-session-codex-requirements.toml missing [features] hooks = true");
    check(count(req, 'command = "/usr/local/bin/vogt-policy-hook codex"') === 2, "codex requirements must wire policy hook twice");
    check(count(req, "\nfailClosed = true") === 2, "codex requirements must set failClosed = true twice");
  }
}

if (failures.length > 0) {
  console.error(failures.join("\n"));
  process.exit(1);
}
console.log("repo contracts: bundle, mobile, voice, public delivery, release workflow, and session image ok");
