import type { AiTerminalApi } from "@shared/ipc";
import { createUnsupportedRemoteApi } from "@shared/remote";

export const TAURI_API_UNAVAILABLE_MESSAGE =
  "Coterm's Rust desktop backend is not connected yet. Tauri commands will be added in phase P4.";

const eventMethods = new Set<PropertyKey>([
  "onEvent",
  "onTerminalData",
  "onTerminalExit",
  "onTerminalListChanged",
  "onTerminalCommand",
  "onDockLayout",
  "onProfilesChanged",
  "onPtyStateChanged",
  "onAttentionChanged",
  "onUsageChanged",
  "onBrowserArtifactSaved",
  "onAgentApiWorldChanged",
]);

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/**
 * P1 renderer-only bridge: keep the real UI loadable without pretending that
 * any desktop operation succeeded. P4 replaces this with the full Tauri API.
 */
export function createUnavailableTauriApi(): AiTerminalApi {
  const remote = createUnsupportedRemoteApi();
  return new Proxy({} as AiTerminalApi, {
    get(_target, property) {
      if (property === "remote") return remote;
      if (property === "isBrowser") return false;
      if (property === "voiceTestHarness") return false;
      if (property === "getPathForFile" || property === "pickAttachmentFiles") return undefined;
      // Do not look like a thenable if a caller wraps the facade in a Promise.
      if (property === "then") return undefined;
      if (eventMethods.has(property)) return () => () => undefined;
      return () => Promise.reject(
        new Error(`${TAURI_API_UNAVAILABLE_MESSAGE} Unavailable method: ${String(property)}.`),
      );
    },
  });
}
