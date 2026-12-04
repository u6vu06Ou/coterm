import { TextDecoder } from "node:util";
import { fileURLToPath } from "node:url";
import { resolve } from "node:path";

import { parseWorkerCommand } from "../src/main/voice/live/livekit-worker-commands.ts";
import { LIVEKIT_WORKER_ENV } from "../src/main/voice/live/livekit-worker-env.ts";
import { parseWorkerEvent } from "../src/main/voice/live/live-voice-worker-bridge.ts";

export const LIVE_VOICE_NDJSON_VERSION = "1";
export const LIVE_VOICE_NDJSON_MAX_LINE_BYTES = 256 * 1024;

export { LIVEKIT_WORKER_ENV };

const utf8 = new TextDecoder("utf-8", { fatal: true });

function required(env, name) {
  const value = env[name]?.trim() ?? "";
  if (!value) throw new Error(`Missing worker env ${name}.`);
  return value;
}

/**
 * Load optional realtime engines only after the transport is ready. A broken
 * native LiveKit FFI must become a degraded-health event, not a module-load
 * crash with no useful response for the Rust host.
 */
export async function createDefaultWorker(env, emit, dependencies = {}) {
  let engine;
  let shutdownSideEffects = async () => undefined;
  const common = {
    url: required(env, LIVEKIT_WORKER_ENV.url),
    apiKey: required(env, LIVEKIT_WORKER_ENV.apiKey),
    apiSecret: required(env, LIVEKIT_WORKER_ENV.apiSecret),
    room: required(env, LIVEKIT_WORKER_ENV.room),
    voiceSessionId: required(env, LIVEKIT_WORKER_ENV.voiceSessionId),
  };
  const provider = env[LIVEKIT_WORKER_ENV.provider] || "cascade";
  if (provider === "gemini") {
    const loadGemini = dependencies.loadGemini ?? (() => import("../src/main/voice/live/worker/gemini-live-engine.ts"));
    const loadDuplex = dependencies.loadDuplex ?? (() => import("../src/main/voice/live/worker/duplex-engine.ts"));
    const { GeminiLiveEngine } = await loadGemini();
    const { shutdownWorkerSideEffects } = await loadDuplex();
    shutdownSideEffects = shutdownWorkerSideEffects;
    engine = new GeminiLiveEngine(
      {
        ...common,
        geminiApiKey: required(env, LIVEKIT_WORKER_ENV.geminiApiKey),
        geminiModel: env[LIVEKIT_WORKER_ENV.geminiModel] || "gemini-3.1-flash-live-preview",
        responseLanguage: env[LIVEKIT_WORKER_ENV.geminiLanguage] || "zh-TW",
      },
      { emit },
    );
  } else {
    const loadDuplex = dependencies.loadDuplex ?? (() => import("../src/main/voice/live/worker/duplex-engine.ts"));
    const { DuplexEngine, shutdownWorkerSideEffects } = await loadDuplex();
    shutdownSideEffects = shutdownWorkerSideEffects;
    engine = new DuplexEngine(
      {
        ...common,
        sttUrl: required(env, LIVEKIT_WORKER_ENV.sttUrl),
        sttModel: env[LIVEKIT_WORKER_ENV.sttModel] ?? "whisper-1",
        sttApiKey: env[LIVEKIT_WORKER_ENV.sttApiKey] ?? "",
        ttsVoice: env[LIVEKIT_WORKER_ENV.ttsVoice] || "zh-TW-HsiaoChenNeural",
      },
      { emit },
    );
  }
  return { engine, shutdownSideEffects };
}

function createLineWriter(output) {
  let pending = Promise.resolve();
  return {
    send(event) {
      let line;
      try {
        const valid = parseWorkerEvent(event);
        line = `${JSON.stringify(valid)}\n`;
        if (Buffer.byteLength(line) > LIVE_VOICE_NDJSON_MAX_LINE_BYTES) return;
      } catch {
        return;
      }
      // The write callback, rather than an unbounded series of immediate
      // writes, preserves event order and observes stdout backpressure.
      pending = pending.then(
        () =>
          new Promise((resolveWrite) => {
            try {
              output.write(line, () => resolveWrite());
            } catch {
              resolveWrite();
            }
          }),
      );
    },
    async close() {
      await pending;
    },
  };
}

function attachCommandReader(input, onCommand, onEnd) {
  let buffered = Buffer.alloc(0);
  let discarding = false;

  const consume = (line) => {
    if (discarding) {
      discarding = false;
      return;
    }
    if (line.length > LIVE_VOICE_NDJSON_MAX_LINE_BYTES) return;
    let raw;
    try {
      raw = JSON.parse(utf8.decode(line));
      onCommand(parseWorkerCommand(raw));
    } catch {
      // Malformed, invalid UTF-8, oversized and audio-shaped commands are
      // deliberately dropped without echoed payloads or secret diagnostics.
    }
  };

  const onData = (chunk) => {
    const bytes = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    buffered = Buffer.concat([buffered, bytes]);
    for (;;) {
      const newline = buffered.indexOf(0x0a);
      if (newline < 0) break;
      const line = buffered.subarray(0, newline);
      buffered = buffered.subarray(newline + 1);
      if (!discarding && line.length > LIVE_VOICE_NDJSON_MAX_LINE_BYTES) {
        discarding = false;
        continue;
      }
      consume(line);
    }
    if (!discarding && buffered.length > LIVE_VOICE_NDJSON_MAX_LINE_BYTES) {
      buffered = Buffer.alloc(0);
      discarding = true;
    }
  };
  const cleanup = () => {
    input.off("data", onData);
    input.off("end", onEnd);
    input.off("close", onEnd);
    input.off("error", onEnd);
    input.pause();
  };
  input.on("data", onData);
  input.once("end", onEnd);
  input.once("close", onEnd);
  input.once("error", onEnd);
  input.resume();
  return cleanup;
}

/**
 * Run one realtime worker. Dependencies are injectable for offline protocol
 * tests; production defaults are the original DuplexEngine/GeminiLiveEngine.
 * Resolves only after the same single-use shutdown path has disposed the
 * engine, stopped side effects and drained control events.
 */
export async function runLiveVoiceSidecar(options = {}) {
  const input = options.input ?? process.stdin;
  const output = options.output ?? process.stdout;
  const errorOutput = options.errorOutput ?? process.stderr;
  const env = options.env ?? process.env;
  const signalTarget = options.signalTarget ?? process;
  const createWorker = options.createWorker ?? createDefaultWorker;
  const writer = createLineWriter(output);
  const emit = (event) => writer.send(event);

  let engine;
  let shutdownSideEffects = async () => undefined;
  let detachInput = () => undefined;
  let removeSignals = () => undefined;
  let shutdownPromise;
  let resolveShutdown;
  let shuttingDown = false;
  const completed = new Promise((resolveCompleted) => {
    resolveShutdown = resolveCompleted;
  });

  const shutdown = (code) => {
    if (shuttingDown) return completed;
    shuttingDown = true;
    detachInput();
    removeSignals();
    shutdownPromise = (async () => {
      try {
        if (engine) await engine.dispose();
      } catch {
        // A native engine may fail synchronously or asynchronously on close.
      }
      try {
        await shutdownSideEffects();
      } catch {
        // Shutdown remains best-effort, matching the original worker boundary.
      }
      await writer.close();
    })();
    void shutdownPromise.then(() => resolveShutdown(code));
    return completed;
  };

  const onSignal = () => void shutdown(0);

  try {
    if (env.COTERM_LIVE_VOICE_NDJSON_VERSION !== LIVE_VOICE_NDJSON_VERSION) {
      throw new Error("Live voice worker requires NDJSON protocol version 1.");
    }
    ({ engine, shutdownSideEffects } = await createWorker(env, emit));
    signalTarget.once("SIGTERM", onSignal);
    signalTarget.once("SIGINT", onSignal);
    removeSignals = () => {
      signalTarget.off("SIGTERM", onSignal);
      signalTarget.off("SIGINT", onSignal);
    };
    detachInput = attachCommandReader(
      input,
      (command) => {
        if (!engine || shuttingDown) return;
        if (command.type === "speak") engine.speak(command.text);
        else if (command.type === "stop-speaking") engine.stopSpeaking();
        else void shutdown(0);
      },
      () => void shutdown(0),
    );
    if (shuttingDown) {
      // EOF/signal during lazy native-module loading must not start a room.
      await shutdown(0);
      return 0;
    }
    const outcome = await Promise.race([
      Promise.resolve()
        .then(() => engine.start())
        .then(
          () => ({ kind: "started" }),
          (error) => ({ kind: "start-failed", error }),
        ),
      completed.then((code) => ({ kind: "shutdown", code })),
    ]);
    if (outcome.kind === "start-failed") throw outcome.error;
    if (outcome.kind === "shutdown") return outcome.code;
    return await completed;
  } catch (error) {
    try {
      const detail = error instanceof Error ? `${error.name}: ${error.message}` : "unknown";
      errorOutput.write(`${`live-voice-worker start failed: ${detail}`.slice(0, 300)}\n`);
    } catch {
      // Diagnostics are best-effort and never prevent process cleanup.
    }
    emit({ type: "health", state: "degraded", atMs: Date.now(), reasonCode: "worker-start-failed" });
    await shutdown(1);
    return 1;
  } finally {
    detachInput();
    removeSignals();
    if (shutdownPromise) await shutdownPromise;
    else await writer.close();
  }
}

const isDirectExecution = process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectExecution) {
  process.exitCode = await runLiveVoiceSidecar();
}
