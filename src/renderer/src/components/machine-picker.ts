import type { RemoteMachine } from "@shared/remote";

export const LOCAL_MACHINE_ID = "local";

/** A selected machine must still be connected when the launch button is used.
 * Removed, connecting and newly-offline machines fall back to this PC. */
export function resolveMachineSelection(
  selectedId: string,
  machines: readonly RemoteMachine[],
): string {
  if (selectedId === LOCAL_MACHINE_ID) return LOCAL_MACHINE_ID;
  const machine = machines.find((candidate) => candidate.id === selectedId);
  return machine?.status === "connected" ? selectedId : LOCAL_MACHINE_ID;
}

/** Translation key for a transport state, or the daemon's concrete error. */
export function remoteMachineDisabledReason(machine: RemoteMachine): string | null {
  if (machine.status === "connected") return null;
  if (machine.status === "connecting") return "remote.status.connecting";
  return machine.lastError?.trim() || "remote.status.offline";
}
