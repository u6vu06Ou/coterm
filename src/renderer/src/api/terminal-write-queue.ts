import type { TerminalWriteInput } from "@shared/types";

export type TerminalWriteSender = (input: TerminalWriteInput) => Promise<unknown>;
export type QueuedTerminalWrite = (input: TerminalWriteInput) => Promise<void>;

type PendingWrite = {
  input: TerminalWriteInput;
  waiters: Array<{ resolve: () => void; reject: (error: unknown) => void }>;
};

type TerminalQueue = {
  inFlight: boolean;
  pending: PendingWrite[];
};

const MAX_WRITE_UTF16 = 1_000_000;

// Ordinary terminal input has no individually observable backend result, so
// adjacent writes can share one IPC request. Shell-ready writes, submissions
// and retryable mutations stay separate: their timing, pending-human-turn and
// exactly-once semantics are part of their contract.
function canCoalesce(previous: TerminalWriteInput, next: TerminalWriteInput): boolean {
  return previous.clientMutationId === undefined &&
    next.clientMutationId === undefined &&
    previous.waitForShellReady !== true &&
    next.waitForShellReady !== true &&
    !previous.data.includes("\r") && !previous.data.includes("\n") &&
    !next.data.includes("\r") && !next.data.includes("\n") &&
    previous.source === next.source &&
    previous.data.length + next.data.length <= MAX_WRITE_UTF16;
}

/**
 * Per-terminal ordered input with no concurrent invokes for the same PTY.
 *
 * The first key invokes synchronously. Keys arriving during that round-trip are
 * appended to one following batch; every caller still receives its own promise.
 * Different terminals use independent queues and cannot block one another.
 */
export function createTerminalWriteQueue(send: TerminalWriteSender): QueuedTerminalWrite {
  const queues = new Map<string, TerminalQueue>();

  const pump = (terminalId: string, queue: TerminalQueue): void => {
    if (queue.inFlight) return;
    const next = queue.pending.shift();
    if (!next) {
      queues.delete(terminalId);
      return;
    }
    queue.inFlight = true;
    let request: Promise<unknown>;
    try {
      request = send(next.input);
    } catch (error) {
      request = Promise.reject(error instanceof Error ? error : new Error(String(error)));
    }
    void request.then(
      () => {
        for (const waiter of next.waiters) waiter.resolve();
      },
      (error: unknown) => {
        for (const waiter of next.waiters) waiter.reject(error);
      },
    ).then(() => {
      queue.inFlight = false;
      pump(terminalId, queue);
    });
  };

  return (input) => new Promise<void>((resolve, reject) => {
    let queue = queues.get(input.terminalId);
    if (!queue) {
      queue = { inFlight: false, pending: [] };
      queues.set(input.terminalId, queue);
    }

    const previous = queue.pending.at(-1);
    if (previous && canCoalesce(previous.input, input)) {
      previous.input = { ...previous.input, data: previous.input.data + input.data };
      previous.waiters.push({ resolve, reject });
      return;
    }

    queue.pending.push({ input, waiters: [{ resolve, reject }] });
    pump(input.terminalId, queue);
  });
}
