import assert from "node:assert/strict";
import { PassThrough } from "node:stream";
import readline from "node:readline";
import test from "node:test";

import { runClaudeAgentSdkSidecar } from "./claude-agent-sdk-sidecar.mjs";

function harness(queryImpl) {
  const input = new PassThrough();
  const output = new PassThrough();
  const lines = readline.createInterface({ input: output, crlfDelay: Infinity });
  const records = lines[Symbol.asyncIterator]();
  const running = runClaudeAgentSdkSidecar({ input, output, queryImpl });
  const send = (message) => input.write(`${JSON.stringify(message)}\n`);
  const next = async () => {
    const message = await records.next();
    assert.equal(message.done, false);
    return JSON.parse(message.value);
  };
  return { input, output, lines, running, send, next };
}

test("sidecar preserves SDK options and round-trips approval, input, records and usage", async () => {
  let captured;
  const h = harness(({ prompt, options }) => {
    captured = { prompt, options };
    return (async function* () {
      const permission = await options.canUseTool(
        "Bash",
        { command: "pwd" },
        {
          signal: options.abortController.signal,
          toolUseID: "tool-1",
          decisionReason: "workspace command",
          blockedPath: null,
          agentID: "agent-1",
          suggestions: [{ type: "addRules", behavior: "allow", rules: [{ toolName: "Bash" }] }],
        },
      );
      assert.deepEqual(permission, {
        behavior: "allow",
        updatedInput: { command: "pwd", timeout: 10 },
        updatedPermissions: [{ type: "addRules", behavior: "allow", rules: [{ toolName: "Bash" }] }],
      });
      const answer = await options.canUseTool(
        "AskUserQuestion",
        { questions: [{ question: "Which?", header: "Choice" }] },
        { signal: options.abortController.signal, toolUseID: "tool-2" },
      );
      assert.deepEqual(answer, {
        behavior: "allow",
        updatedInput: {
          questions: [{ question: "Which?", header: "Choice" }],
          answers: { Choice: "A, Custom" },
        },
      });
      yield { type: "assistant", session_id: "session-live", message: { content: [] } };
      yield {
        type: "result",
        subtype: "success",
        session_id: "session-live",
        result: "done",
        usage: { input_tokens: 12, output_tokens: 7 },
      };
    })();
  });

  h.send({
    type: "start",
    runId: "run-1",
    prompt: "Solve this.",
    options: { cwd: "/workspace", model: "opus", sessionId: "session-requested", includePartialMessages: true },
  });
  const approval = await h.next();
  assert.deepEqual(approval, {
    type: "approval.request",
    runId: "run-1",
    requestId: "run-1:1",
    toolName: "Bash",
    input: { command: "pwd" },
    options: {
      decisionReason: "workspace command",
      blockedPath: null,
      toolUseId: "tool-1",
      title: null,
      agentId: "agent-1",
      suggestions: [
        { type: "addRules", behavior: "allow", rules: [{ toolName: "Bash" }] },
      ],
    },
  });
  h.send({
    type: "interaction.resolve",
    runId: "run-1",
    requestId: approval.requestId,
    resolution: {
      behavior: "allow",
      updatedInput: { command: "pwd", timeout: 10 },
      updatedPermissions: [{ type: "addRules", behavior: "allow", rules: [{ toolName: "Bash" }] }],
    },
  });

  const input = await h.next();
  assert.equal(input.type, "input.request");
  assert.equal(input.toolName, "AskUserQuestion");
  assert.equal(input.options.toolUseId, "tool-2");
  assert.equal(input.options.agentId, null);
  h.send({
    type: "interaction.resolve",
    runId: "run-1",
    requestId: input.requestId,
    resolution: {
      behavior: "allow",
      updatedInput: {
        questions: [{ question: "Which?", header: "Choice" }],
        answers: { Choice: "A, Custom" },
      },
    },
  });

  assert.equal((await h.next()).type, "record");
  assert.equal((await h.next()).type, "record");
  const result = await h.next();
  assert.deepEqual(result, {
    type: "result",
    runId: "run-1",
    sessionId: "session-live",
    finalText: "done",
    usage: { input_tokens: 12, output_tokens: 7 },
  });
  assert.equal(await h.running, 0);
  assert.equal(captured.prompt, "Solve this.");
  assert.equal(captured.options.cwd, "/workspace");
  assert.equal(captured.options.model, "opus");
  assert.equal(captured.options.sessionId, "session-requested");
  assert.equal(captured.options.includePartialMessages, true);
  assert.equal(captured.options.env.PYTHONIOENCODING, process.env.PYTHONIOENCODING);
  assert.equal(captured.options.abortController instanceof AbortController, true);
  h.lines.close();
});

test("cancel aborts the SDK query without exposing prompt or tool data in an error", async () => {
  let capturedSignal;
  const h = harness(({ options }) => {
    capturedSignal = options.abortController.signal;
    return (async function* () {
      yield { type: "system", subtype: "init", session_id: "session-1" };
      await new Promise((resolve, reject) => {
        options.abortController.signal.addEventListener("abort", () => reject(new Error("aborted")), { once: true });
      });
    })();
  });
  h.send({ type: "start", runId: "run-cancel", prompt: "private prompt", options: {} });
  assert.equal((await h.next()).type, "record");
  h.send({ type: "cancel", runId: "run-cancel" });
  const error = await h.next();
  assert.equal(error.type, "error");
  assert.equal(error.runId, "run-cancel");
  assert.equal(error.cancelled, true);
  assert.equal(error.message.includes("private prompt"), false);
  assert.equal(capturedSignal.aborted, true);
  assert.equal(await h.running, 0);
  h.lines.close();
});

test("malformed input fails explicitly instead of starting a query", async () => {
  let called = false;
  const h = harness(() => {
    called = true;
    return (async function* () {})();
  });
  h.send("{not-json\n");
  const error = await h.next();
  assert.equal(error.type, "error");
  assert.equal(error.message, "Claude Agent SDK sidecar protocol failed.");
  assert.equal(await h.running, 1);
  assert.equal(called, false);
  h.lines.close();
});
