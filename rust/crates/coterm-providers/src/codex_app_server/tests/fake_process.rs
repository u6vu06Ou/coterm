//! Native, line-delimited Codex fake used by the app-server integration tests.
//!
//! The current libtest binary is re-executed with an environment-selected entry
//! point. This avoids shell quoting, CRT buffering and orphaned shell children on
//! Windows while exercising the exact same subprocess protocol on every host.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fs::{self, File},
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process,
};

use serde_json::{Value, json};

use super::{THREAD, TURN};

const CONFIG_ENV: &str = "COTERM_TEST_CODEX_FAKE_CONFIG";
const LOG_ENV: &str = "COTERM_TEST_CODEX_FAKE_LOG";
const CONFIG_FILE: &str = "fake-codex-mode";
const ENTRYPOINT: &str =
    "codex_app_server::tests::codex_app_server_runs_fresh_turn_with_attachments_events_and_usage";

pub(super) fn fake_codex(root: &Path, mode: &str) -> (PathBuf, PathBuf) {
    fs::write(root.join(CONFIG_FILE), mode).unwrap();
    (env::current_exe().unwrap(), root.join("observed.log"))
}

pub(super) fn libtest_prefix_args() -> Vec<String> {
    ["--exact", ENTRYPOINT, "--nocapture", "--"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

pub(super) fn launch_environment(root: &Path, log: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            CONFIG_ENV.to_owned(),
            root.join(CONFIG_FILE).to_string_lossy().into_owned(),
        ),
        (LOG_ENV.to_owned(), log.to_string_lossy().into_owned()),
    ])
}

pub(super) fn run_if_configured() -> bool {
    if env::var_os(CONFIG_ENV).is_none() {
        return false;
    }
    run();
    true
}

fn run() {
    let config = env::var_os(CONFIG_ENV).expect("fake Codex config path");
    let mode = fs::read_to_string(config).unwrap().trim().to_owned();
    let log = env::var_os(LOG_ENV).expect("fake Codex log path");
    let mut log = File::create(log).unwrap();
    let forwarded_args = env::args_os()
        .skip_while(|argument| argument != OsStr::new("--"))
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(log, "pid={}", process::id()).unwrap();
    writeln!(log, "args={forwarded_args}").unwrap();
    writeln!(log, "token={}", env::var("GLM_API_KEY").unwrap_or_default()).unwrap();
    writeln!(
        log,
        "leaked={}",
        env::var("OPENAI_API_KEY").unwrap_or_else(|_| "unset".to_owned())
    )
    .unwrap();
    writeln!(log, "mode={mode}").unwrap();
    log.flush().unwrap();

    // Emit diagnostics before reading stdin so the stderr trailer exists even
    // if the parent's short timeout kills the child during startup.
    if mode == "initialize-timeout" {
        for index in 0..60 {
            eprintln!("line-{index}");
        }
        io::stderr().flush().unwrap();
    }

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut stdout = io::stdout().lock();
    let mut first_started = false;
    let mut second_started = false;
    while let Some(line) = lines.next() {
        let line = line.unwrap();
        writeln!(log, "{line}").unwrap();
        log.flush().unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            match (mode.as_str(), message.get("id").and_then(Value::as_u64)) {
                ("interactions", Some(99)) => send(
                    &mut stdout,
                    json!({"id":100,"method":"item/tool/requestUserInput","params":{"threadId":THREAD,"turnId":TURN,"questions":[]}}),
                ),
                ("interactions", Some(100)) => {
                    send_final_exchange(&mut stdout, THREAD, TURN, "finished 完成 ✅")
                }
                ("deny-approval", Some(99)) => {
                    send_final_exchange(&mut stdout, THREAD, TURN, "finished 完成 ✅")
                }
                ("deny-input", Some(100)) => {
                    for _ in lines.by_ref() {}
                    return;
                }
                _ => {}
            }
            continue;
        };

        match method {
            "initialize" => {
                if mode == "initialize-timeout" {
                    // Diagnostics were already emitted at startup.
                    for _ in lines.by_ref() {}
                    return;
                }
                stdout.write_all(b"not protocol json\n").unwrap();
                respond(&mut stdout, &message, json!({}), true);
            }
            "thread/start" => respond(
                &mut stdout,
                &message,
                json!({"thread":{"id":THREAD}}),
                false,
            ),
            "thread/resume" => {
                let thread = message
                    .pointer("/params/threadId")
                    .and_then(Value::as_str)
                    .unwrap_or(THREAD);
                respond(
                    &mut stdout,
                    &message,
                    json!({"thread":{"id":thread}}),
                    false,
                );
            }
            "turn/start" => {
                if mode == "concurrent" {
                    let first = message
                        .pointer("/params/input/0/text")
                        .and_then(Value::as_str)
                        == Some("first");
                    let (thread, turn, text) = if first {
                        ("thread-A", "turn-A", "first done")
                    } else {
                        ("thread-B", "turn-B", "second done")
                    };
                    respond(&mut stdout, &message, json!({"turn":{"id":turn}}), false);
                    if first {
                        first_started = true;
                        if second_started {
                            send_final_exchange(&mut stdout, thread, turn, text);
                        }
                    } else {
                        second_started = true;
                        send_final_exchange(&mut stdout, thread, turn, text);
                        if first_started {
                            send_final_exchange(&mut stdout, "thread-A", "turn-A", "first done");
                        }
                    }
                    continue;
                }

                respond(&mut stdout, &message, json!({"turn":{"id":TURN}}), false);
                match mode.as_str() {
                    "crash" => {
                        eprintln!("diagnostic failure");
                        io::stderr().flush().unwrap();
                        process::exit(7);
                    }
                    "quota" => send(
                        &mut stdout,
                        json!({"method":"turn/completed","params":{"threadId":THREAD,"turn":{"id":TURN,"status":"failed","error":{"message":"Usage limit reached"}}}}),
                    ),
                    "stall" => {
                        // A benign notification after the turn/start response
                        // proves the parent parsed the response and entered
                        // wait_for_turn, so a later cancel must interrupt.
                        send(
                            &mut stdout,
                            json!({"method":"turn/plan/updated","params":{"threadId":THREAD,"turnId":TURN,"explanation":null,"plan":[]}}),
                        );
                    }
                    "interactions" => send(
                        &mut stdout,
                        json!({"id":99,"method":"item/commandExecution/requestApproval","params":{"threadId":THREAD,"turnId":TURN,"command":"git status"}}),
                    ),
                    "deny-approval" => send(
                        &mut stdout,
                        json!({"id":99,"method":"item/fileChange/requestApproval","params":{"threadId":THREAD,"turnId":TURN,"reason":"edit file"}}),
                    ),
                    "deny-input" => send(
                        &mut stdout,
                        json!({"id":100,"method":"item/tool/requestUserInput","params":{"threadId":THREAD,"turnId":TURN}}),
                    ),
                    _ => send_success_events(&mut stdout),
                }
            }
            "turn/interrupt" if mode != "stall" => respond(&mut stdout, &message, json!({}), false),
            _ => {}
        }
    }
}

fn respond(out: &mut impl Write, request: &Value, result: Value, crlf: bool) {
    send_with_ending(
        out,
        &json!({"id":request.get("id").cloned().unwrap_or(Value::Null),"result":result}),
        crlf,
    );
}

fn send_final_exchange(out: &mut impl Write, thread: &str, turn: &str, text: &str) {
    send(
        out,
        json!({"method":"item/completed","params":{"threadId":thread,"turnId":turn,"item":{"type":"agentMessage","phase":"final_answer","text":text}}}),
    );
    send(
        out,
        json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed","error":null}}}),
    );
}

fn send_success_events(out: &mut impl Write) {
    for event in [
        json!({"method":"turn/plan/updated","params":{"threadId":THREAD,"turnId":TURN,"explanation":null,"plan":[{"step":"one"}]}}),
        json!({"method":"item/started","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"commandExecution","id":"command","command":"pwd"}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"commandExecution","id":"command","command":"pwd"}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"reasoning","id":"reason","summary":["why"],"content":[]}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"fileChange","id":"file","changes":[]}}}),
        json!({"method":"item/started","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"mcpToolCall","id":"tool","tool":"search"}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"mcpToolCall","id":"tool","tool":"search"}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":TURN,"item":{"type":"imageView","id":"image","path":"image.png"}}}),
        json!({"method":"thread/tokenUsage/updated","params":{"threadId":THREAD,"turnId":TURN,"tokenUsage":{"total":{"inputTokens":12,"outputTokens":7},"modelContextWindow":170000}}}),
        json!({"method":"thread/compacted","params":{"threadId":THREAD,"turnId":TURN,"compactedAt":"2026-06-23T05:00:00.000Z","reason":"context_limit"}}),
        json!({"method":"item/completed","params":{"threadId":"other","turnId":TURN,"item":{"type":"agentMessage","phase":"final_answer","text":"wrong thread"}}}),
        json!({"method":"item/completed","params":{"threadId":THREAD,"turnId":"other","item":{"type":"agentMessage","phase":"final_answer","text":"wrong turn"}}}),
    ] {
        send(out, event);
    }
    send_final_exchange(out, THREAD, TURN, "finished 完成 ✅");
}

fn send(out: &mut impl Write, message: Value) {
    send_with_ending(out, &message, false);
}

fn send_with_ending(out: &mut impl Write, message: &Value, crlf: bool) {
    serde_json::to_writer(&mut *out, message).unwrap();
    out.write_all(if crlf { b"\r\n" } else { b"\n" }).unwrap();
    out.flush().unwrap();
}
