// The per-project forge-triage switch: Off / Draft / Auto-reply, plus the two
// "also" switches. It lives in the project overview and in the Community
// header, so it is one component.
//
// The write rules this file keeps (docs/design/forge-triage.md §4, §6):
//
//   1. **Arming speaks on a forge.** Draft and Auto-reply need the
//      `writeback` scope, and Auto-reply posts publicly, so choosing it says
//      so before anything is sent.
//   2. **A write says who asked for it.** The reason is typed by the user;
//      nothing here composes or prefills one.
//   3. **Absence is stated.** A project whose settings cannot be read shows
//      the server's own reason rather than a switch set to "Off".

import { Component, For, Show, createResource, createSignal } from "solid-js";
import {
  getTriageSettings,
  setTriageSettings,
  type TriageMode,
  type TriageSettings,
} from "./vogtApi";

export const TRIAGE_MODES: { mode: TriageMode; label: string }[] = [
  { mode: "off", label: "Off" },
  { mode: "draft", label: "Draft" },
  { mode: "auto_reply", label: "Auto-reply" },
];

interface Change {
  mode?: TriageMode;
  autoAct?: boolean;
  sandboxRepro?: boolean;
}

function describeChange(change: Change): string {
  const parts: string[] = [];
  if (change.mode) {
    parts.push(`mode → ${TRIAGE_MODES.find((m) => m.mode === change.mode)?.label}`);
  }
  if (change.autoAct !== undefined) {
    parts.push(`act on labels and work items: ${change.autoAct ? "on" : "off"}`);
  }
  if (change.sandboxRepro !== undefined) {
    parts.push(`sandboxed repro: ${change.sandboxRepro ? "on" : "off"}`);
  }
  return parts.join(", ");
}

const TriageModeControl: Component<{
  project: string;
  onError?: (message: string) => void;
}> = (props) => {
  const [loaded, { mutate }] = createResource(
    () => props.project,
    async (project) => {
      try {
        return { ok: true as const, value: await getTriageSettings(project) };
      } catch (error) {
        return {
          ok: false as const,
          reason:
            error instanceof Error
              ? error.message
              : "Vogt did not answer.",
        };
      }
    },
  );
  const [pending, setPending] = createSignal<Change | null>(null);
  const [reason, setReason] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);

  const settings = (): TriageSettings | null => {
    const result = loaded();
    return result?.ok ? result.value : null;
  };

  const choose = (change: Change) => {
    setFailure(null);
    setPending(change);
  };

  const cancel = () => {
    setPending(null);
    setReason("");
    setFailure(null);
  };

  const confirm = async () => {
    const current = settings();
    const change = pending();
    const why = reason().trim();
    if (!current || !change || !why || busy()) return;
    setBusy(true);
    setFailure(null);
    try {
      const next = await setTriageSettings({
        project: props.project,
        reason: why,
        expectedRevision: current.revision,
        ...change,
      });
      mutate({ ok: true, value: next });
      cancel();
    } catch (error) {
      const message = error instanceof Error ? error.message : "Vogt refused the change.";
      setFailure(message);
      props.onError?.(message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <section class="community-mode" aria-label={`Forge triage for ${props.project}`}>
      <h3>Forge triage</h3>
      <Show when={loaded()?.ok === false ? loaded() : null}>
        {(result) => (
          <p class="community-muted" role="status">
            Triage settings are unavailable:{" "}
            {(result() as { reason: string }).reason}
          </p>
        )}
      </Show>
      <Show when={settings()}>
        {(current) => (
          <>
            <div class="community-segmented" role="radiogroup" aria-label="Triage mode">
              <For each={TRIAGE_MODES}>
                {(entry) => (
                  <button
                    type="button"
                    role="radio"
                    aria-checked={current().mode === entry.mode}
                    class={current().mode === entry.mode ? "active" : ""}
                    disabled={busy()}
                    onClick={() => {
                      if (current().mode === entry.mode) cancel();
                      else choose({ mode: entry.mode });
                    }}
                  >
                    {entry.label}
                  </button>
                )}
              </For>
            </div>
            <label class="community-switch">
              <input
                type="checkbox"
                checked={current().auto_act}
                disabled={busy()}
                onChange={(event) => choose({ autoAct: event.currentTarget.checked })}
              />
              also act (labels, work items)
            </label>
            <label class="community-switch">
              <input
                type="checkbox"
                checked={current().sandbox_repro}
                disabled={busy()}
                onChange={(event) => choose({ sandboxRepro: event.currentTarget.checked })}
              />
              allow sandboxed repro
            </label>
            <Show when={pending()}>
              {(change) => (
                <div class="community-confirm">
                  <p>
                    {describeChange(change())}.{" "}
                    <Show when={change().mode === "auto_reply"}>
                      <strong>Auto-reply posts publicly on the forge without asking you first.</strong>
                    </Show>
                  </p>
                  <label>
                    <span>Reason (recorded in the audit trail)</span>
                    <input
                      type="text"
                      value={reason()}
                      onInput={(event) => setReason(event.currentTarget.value)}
                      placeholder="Why is this changing? Vogt audits it."
                    />
                  </label>
                  <div class="community-actions">
                    <button
                      type="button"
                      disabled={busy() || reason().trim().length === 0}
                      onClick={() => void confirm()}
                    >
                      Apply
                    </button>
                    <button type="button" disabled={busy()} onClick={cancel}>
                      Cancel
                    </button>
                  </div>
                  <Show when={failure()}>
                    {(message) => (
                      <p class="community-failure" role="alert">
                        {message()}
                      </p>
                    )}
                  </Show>
                </div>
              )}
            </Show>
          </>
        )}
      </Show>
    </section>
  );
};

export default TriageModeControl;
