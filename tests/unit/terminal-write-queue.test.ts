import { describe, expect, it, vi } from "vitest";
import { createTerminalWriteQueue } from "@renderer/api/terminal-write-queue";
import type { TerminalWriteInput } from "@shared/types";

type Deferred = {
  promise: Promise<void>;
  resolve: () => void;
  reject: (error: unknown) => void;
};

function deferred(): Deferred {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const input = (terminalId: string, data: string): TerminalWriteInput => ({ terminalId, data });

describe("ordered Tauri terminal input", () => {
  it("starts the first key immediately and coalesces later keys without reordering", async () => {
    const requests: Deferred[] = [];
    const sent: TerminalWriteInput[] = [];
    const write = createTerminalWriteQueue((next) => {
      sent.push(next);
      const request = deferred();
      requests.push(request);
      return request.promise;
    });

    const writes = ["a", "b", "c", "d"].map((data) => write(input("terminal-1", data)));
    expect(sent).toEqual([input("terminal-1", "a")]);
    expect(requests).toHaveLength(1);

    requests[0]!.resolve();
    await vi.waitFor(() => expect(sent).toHaveLength(2));
    expect(sent[1]).toEqual(input("terminal-1", "bcd"));
    requests[1]!.resolve();
    await Promise.all(writes);

    const fresh = write(input("terminal-1", "fresh"));
    expect(sent).toHaveLength(3);
    requests[2]!.resolve();
    await fresh;
  });

  it("does not coalesce or overtake shell-ready and exactly-once writes", async () => {
    const requests: Deferred[] = [];
    const sent: TerminalWriteInput[] = [];
    const write = createTerminalWriteQueue((next) => {
      sent.push(next);
      const request = deferred();
      requests.push(request);
      return request.promise;
    });
    const mutationId = "0eb2352a-ae25-416a-9501-997c851b41f2";
    const values: TerminalWriteInput[] = [
      { ...input("terminal-1", "launch\r"), waitForShellReady: true },
      { ...input("terminal-1", "retry"), clientMutationId: mutationId },
      { ...input("terminal-1", "voice"), source: "voice" },
    ];
    const writes = values.map(write);

    for (let index = 0; index < values.length; index += 1) {
      await vi.waitFor(() => expect(sent).toHaveLength(index + 1));
      expect(sent[index]).toEqual(values[index]);
      requests[index]!.resolve();
    }
    await Promise.all(writes);
  });

  it("keeps Enter as a separate request for agent pending-input bookkeeping", async () => {
    const requests: Deferred[] = [];
    const sent: TerminalWriteInput[] = [];
    const write = createTerminalWriteQueue((next) => {
      sent.push(next);
      const request = deferred();
      requests.push(request);
      return request.promise;
    });
    const first = write(input("terminal-1", "a"));
    const command = write(input("terminal-1", "b"));
    const submit = write(input("terminal-1", "\r"));
    const nextKey = write(input("terminal-1", "c"));

    requests[0]!.resolve();
    await first;
    await vi.waitFor(() => expect(sent).toHaveLength(2));
    expect(sent[1]).toEqual(input("terminal-1", "b"));
    requests[1]!.resolve();
    await command;
    await vi.waitFor(() => expect(sent).toHaveLength(3));
    expect(sent[2]).toEqual(input("terminal-1", "\r"));
    requests[2]!.resolve();
    await submit;
    await vi.waitFor(() => expect(sent).toHaveLength(4));
    expect(sent[3]).toEqual(input("terminal-1", "c"));
    requests[3]!.resolve();
    await nextKey;
  });

  it("rejects every caller in a failed batch and continues with later input", async () => {
    const requests: Deferred[] = [];
    const sent: TerminalWriteInput[] = [];
    const write = createTerminalWriteQueue((next) => {
      sent.push(next);
      const request = deferred();
      requests.push(request);
      return request.promise;
    });
    const failure = new Error("PTY gone");
    const first = write(input("terminal-1", "a"));
    const second = write(input("terminal-1", "b"));
    const third = write(input("terminal-1", "c"));
    const fourth = write({ ...input("terminal-1", "next"), source: "voice" });

    requests[0]!.resolve();
    await first;
    await vi.waitFor(() => expect(sent).toHaveLength(2));
    expect(sent[1]).toEqual(input("terminal-1", "bc"));
    const secondRejected = expect(second).rejects.toBe(failure);
    const thirdRejected = expect(third).rejects.toBe(failure);
    requests[1]!.reject(failure);
    await Promise.all([secondRejected, thirdRejected]);

    await vi.waitFor(() => expect(sent).toHaveLength(3));
    expect(sent[2]).toEqual({ ...input("terminal-1", "next"), source: "voice" });
    requests[2]!.resolve();
    await fourth;
  });

  it("keeps different terminals independent", async () => {
    const requests: Deferred[] = [];
    const sent: TerminalWriteInput[] = [];
    const write = createTerminalWriteQueue((next) => {
      sent.push(next);
      const request = deferred();
      requests.push(request);
      return request.promise;
    });
    const first = write(input("terminal-1", "a"));
    const second = write(input("terminal-2", "b"));

    expect(sent).toEqual([input("terminal-1", "a"), input("terminal-2", "b")]);
    requests[1]!.resolve();
    await second;
    requests[0]!.resolve();
    await first;
  });

  it("turns a synchronous transport failure into a rejected caller promise", async () => {
    const failure = new Error("IPC unavailable");
    const write = createTerminalWriteQueue(vi.fn(() => { throw failure; }));
    await expect(write(input("terminal-1", "a"))).rejects.toBe(failure);
  });
});
