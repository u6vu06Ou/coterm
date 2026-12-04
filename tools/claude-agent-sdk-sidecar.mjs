import { once } from "node:events";
import readline from "node:readline";
import { pathToFileURL } from "node:url";

import { query } from "@anthropic-ai/claude-agent-sdk";

const PROTOCOL_ERROR = "Claude Agent SDK sidecar protocol failed.";

/**
 * Run exactly one Claude Agent SDK query over typed NDJSON.
 *
 * Host -> sidecar: start, interaction.resolve, cancel.
 * Sidecar -> host: record, approval.request, input.request, result, error.
 * Prompts, tool inputs and SDK options are protocol data; none are logged.
 */
export async function runClaudeAgentSdkSidecar({
  input = process.stdin,
  output = process.stdout,
  queryImpl = query,
} = {}) {
  const lines = readline.createInterface({ input, crlfDelay: Infinity });
  const iterator = lines[Symbol.asyncIterator]();
  const first = await iterator.next();
  if (first.done) return 1;

  let start;
  try {
    start = parseMessage(first.value);
    if (start.type !== "start" || !nonEmptyString(start.runId) || typeof start.prompt !== "string") {
      throw new Error(PROTOCOL_ERROR);
    }
  } catch {
    await emit(output, { type: "error", message: PROTOCOL_ERROR });
    lines.close();
    return 1;
  }

  const runId = start.runId;
  const abortController = new AbortController();
  const pending = new Map();
  let requestSequence = 0;
  let commandFailure = null;

  const rejectPending = (error) => {
    for (const request of pending.values()) request.reject(error);
    pending.clear();
  };

  const commands = (async () => {
    try {
      for await (const line of iterator) {
        let message;
        try {
          message = parseMessage(line);
        } catch (error) {
          commandFailure = error;
          break;
        }
        if (message.runId !== runId) {
          commandFailure = new Error(PROTOCOL_ERROR);
          break;
        }
        if (message.type === "cancel") {
          abortController.abort();
          continue;
        }
        if (message.type !== "interaction.resolve" || !nonEmptyString(message.requestId)) {
          commandFailure = new Error(PROTOCOL_ERROR);
          break;
        }
        const request = pending.get(message.requestId);
        if (!request) {
          commandFailure = new Error(PROTOCOL_ERROR);
          break;
        }
        pending.delete(message.requestId);
        request.resolve(message.resolution);
      }
    } catch (error) {
      commandFailure = error instanceof Error ? error : new Error(PROTOCOL_ERROR);
    }
    if (commandFailure) {
      rejectPending(commandFailure);
      abortController.abort();
    }
  })();

  const requestInteraction = async (type, toolName, toolInput, options) => {
    if (abortController.signal.aborted) throw abortError();
    if (commandFailure) throw commandFailure;
    requestSequence += 1;
    const requestId = `${runId}:${requestSequence}`;
    const response = new Promise((resolve, reject) => {
      pending.set(requestId, { resolve, reject });
    });
    await emit(output, {
      type,
      runId,
      requestId,
      toolName,
      input: toolInput,
      options: {
        decisionReason: options.decisionReason ?? null,
        blockedPath: options.blockedPath ?? null,
        toolUseId: options.toolUseID ?? null,
        title: options.title ?? null,
        agentId: options.agentID ?? null,
        suggestions: options.suggestions ?? null,
      },
    });
    return response;
  };

  let latestSessionId = nonEmptyString(start.options?.resume) ? start.options.resume : null;
  let latestResult = null;
  try {
    const sdkOptions = {
      ...start.options,
      abortController,
      canUseTool: async (toolName, toolInput, options) => {
        const type = toolName === "AskUserQuestion" ? "input.request" : "approval.request";
        return requestInteraction(type, toolName, toolInput, options);
      },
      env: { ...process.env },
    };
    const stream = queryImpl({ prompt: start.prompt, options: sdkOptions });
    for await (const record of stream) {
      if (nonEmptyString(record?.session_id)) latestSessionId = record.session_id;
      if (record?.type === "result") latestResult = record;
      await emit(output, { type: "record", runId, record });
    }
    if (commandFailure) throw commandFailure;
    await emit(output, {
      type: "result",
      runId,
      sessionId: latestSessionId,
      finalText: typeof latestResult?.result === "string" ? latestResult.result : "",
      usage: latestResult?.usage ?? null,
    });
    lines.close();
    await commands;
    return 0;
  } catch (error) {
    const cancelled = abortController.signal.aborted;
    await emit(output, {
      type: "error",
      runId,
      cancelled,
      message: error instanceof Error ? error.message : PROTOCOL_ERROR,
    });
    lines.close();
    await commands;
    return cancelled ? 0 : 1;
  }
}

function parseMessage(line) {
  const message = JSON.parse(line);
  if (!message || typeof message !== "object" || Array.isArray(message)) {
    throw new Error(PROTOCOL_ERROR);
  }
  return message;
}

function nonEmptyString(value) {
  return typeof value === "string" && value.length > 0;
}

function abortError() {
  return new Error("Claude run was cancelled.");
}

async function emit(output, message) {
  if (!output.write(`${JSON.stringify(message)}\n`)) await once(output, "drain");
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = await runClaudeAgentSdkSidecar();
}
