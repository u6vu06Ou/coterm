//! Fixed read-only Codex app-server transport for AgentApi workflow reviews.
//!
//! This is deliberately narrower than the general Codex provider port in P6.3:
//! one fresh thread and one turn per review, with no human approval path.
//! The caller owns the overall review deadline; each JSON-RPC request also has
//! the original adapter's 60-second timeout.

use std::{collections::BTreeMap, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use coterm_core::{AgentApiReviewRunResult, AgentApiReviewer, AgentApiSettingsProvider};
use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use tokio_util::sync::CancellationToken;
use url::Url;

const JSON_LINE_LIMIT: usize = 1_000_000;
const STDERR_LIMIT: u64 = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_LOCAL_AUTH_TOKEN: &str = "coterm-local-dev";

/// Native implementation of the fixed `codex-local-main` reviewer port.
/// Settings are read on every run, preserving custom-profile/model hot reload.
pub struct CodexAgentApiReviewer {
    executable: PathBuf,
    settings: Arc<dyn AgentApiSettingsProvider>,
}

impl CodexAgentApiReviewer {
    pub fn new(settings: Arc<dyn AgentApiSettingsProvider>) -> Self {
        Self {
            executable: PathBuf::from("codex"),
            settings,
        }
    }

    /// Supply an already-resolved Codex executable. The production composition
    /// uses `new`; P6.1 executable discovery can reuse this same boundary.
    pub fn with_executable(
        settings: Arc<dyn AgentApiSettingsProvider>,
        executable: PathBuf,
    ) -> Self {
        Self {
            executable,
            settings,
        }
    }

    #[cfg(all(test, unix))]
    fn with_test_settings(executable: PathBuf, settings: Value) -> Self {
        struct StaticSettings(Value);

        impl AgentApiSettingsProvider for StaticSettings {
            fn settings(&self) -> Result<Value, String> {
                Ok(self.0.clone())
            }
        }

        Self::with_executable(Arc::new(StaticSettings(settings)), executable)
    }
}

struct LaunchConfig {
    args: Vec<String>,
    environment: BTreeMap<String, String>,
}

#[async_trait]
impl AgentApiReviewer for CodexAgentApiReviewer {
    async fn run_workflow_review(
        &self,
        workspace_path: &str,
        prompt: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiReviewRunResult, String> {
        if cancellation.is_cancelled() {
            return Err("Codex reviewer was canceled.".to_owned());
        }
        let config = reviewer_launch_config(&self.settings.settings()?)?;
        let mut command = Command::new(&self.executable).no_console_window();
        command
            .args(&config.args)
            .env_clear()
            .envs(config.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .map_err(|_| "Codex CLI could not be started.".to_owned())?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Codex reviewer stdin is unavailable.".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Codex reviewer stdout is unavailable.".to_owned())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Codex reviewer stderr is unavailable.".to_owned())?;
        let stderr_task = tokio::spawn(discard_bounded(stderr, STDERR_LIMIT));
        let result = run_review_turn(
            &mut child,
            &mut stdin,
            stdout,
            workspace_path,
            prompt,
            cancellation,
        )
        .await;
        drop(stdin);
        let _ = shutdown(&mut child).await;
        let _ = stderr_task.await;
        result
    }
}

fn reviewer_launch_config(settings: &Value) -> Result<LaunchConfig, String> {
    let custom = settings
        .get("customProfiles")
        .and_then(Value::as_object)
        .and_then(|profiles| profiles.get("codex-local-main"))
        .and_then(Value::as_object);
    let proxy = settings
        .get("proxyUrl")
        .and_then(Value::as_str)
        .unwrap_or("http://127.0.0.1:8787");
    let base_url = custom
        .and_then(|profile| profile.get("baseUrl"))
        .and_then(Value::as_str)
        .unwrap_or(proxy);
    if !is_loopback_proxy_url(base_url) {
        return Err("Codex reviewer requires an explicit loopback proxy URL.".to_owned());
    }

    let model = profile_string(custom, "model").unwrap_or("my-glm-flash");
    let provider_name = profile_string(custom, "label").unwrap_or("GLM Local Flash");
    let effort = profile_string(custom, "reasoningEffort").unwrap_or("high");
    let context_window = profile_number(custom, "contextWindow").unwrap_or(170_000);
    let max_output = profile_number(custom, "maxOutputTokens").unwrap_or(32_768);
    let compact_limit = profile_number(custom, "autoCompactTokenLimit").unwrap_or(150_000);
    let compact_scope = profile_string(custom, "autoCompactScope").unwrap_or("total");
    let base_url = format!("{}/v1", base_url.trim_end_matches('/'));
    let args = vec![
        "app-server".into(),
        "--listen".into(),
        "stdio://".into(),
        "-c".into(),
        "model_provider=\"glm\"".into(),
        "-c".into(),
        format!("model={}", json_string(model)),
        "-c".into(),
        format!("model_context_window={context_window}"),
        "-c".into(),
        format!("model_max_output_tokens={max_output}"),
        "-c".into(),
        format!("model_auto_compact_token_limit={compact_limit}"),
        "-c".into(),
        format!(
            "model_auto_compact_token_limit_scope={}",
            json_string(compact_scope)
        ),
        "-c".into(),
        format!("model_reasoning_effort={}", json_string(effort)),
        "-c".into(),
        format!("model_providers.glm.name={}", json_string(provider_name)),
        "-c".into(),
        format!("model_providers.glm.base_url={}", json_string(&base_url)),
        "-c".into(),
        "model_providers.glm.env_key=\"GLM_API_KEY\"".into(),
        "-c".into(),
        "model_providers.glm.wire_api=\"responses\"".into(),
    ];
    let token = custom
        .and_then(|profile| profile.get("env"))
        .and_then(Value::as_object)
        .and_then(|env| env.get("GLM_API_KEY"))
        .and_then(Value::as_str)
        .or_else(|| profile_string(custom, "authToken"))
        .unwrap_or(DEFAULT_LOCAL_AUTH_TOKEN);
    let mut environment = sanitized_child_environment(std::env::vars());
    environment.insert("GLM_API_KEY".into(), token.into());
    Ok(LaunchConfig { args, environment })
}

fn profile_string<'a>(profile: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    profile?.get(key)?.as_str()
}

fn profile_number(profile: Option<&Map<String, Value>>, key: &str) -> Option<i64> {
    profile?.get(key)?.as_i64()
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a string cannot fail")
}

fn is_loopback_proxy_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "http"
            && matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
            )
    })
}

async fn run_review_turn(
    child: &mut Child,
    stdin: &mut ChildStdin,
    stdout: ChildStdout,
    workspace_path: &str,
    prompt: &str,
    cancellation: CancellationToken,
) -> Result<AgentApiReviewRunResult, String> {
    let mut stdout = BufReader::new(stdout);
    request(
        child,
        stdin,
        &mut stdout,
        1,
        "initialize",
        json!({
            "clientInfo": {"name": "ai-terminal", "title": "Coterm", "version": "1.0.0"},
            "capabilities": {
                "experimentalApi": true,
                "requestAttestation": false,
                "optOutNotificationMethods": ["item/agentMessage/delta"]
            }
        }),
        &cancellation,
    )
    .await?;
    write_message(stdin, &json!({"method": "initialized"})).await?;
    let thread = request(
        child,
        stdin,
        &mut stdout,
        2,
        "thread/start",
        json!({
            "cwd": workspace_path,
            "runtimeWorkspaceRoots": [workspace_path],
            "approvalPolicy": "never",
            "sandbox": "read-only",
            "threadSource": "user"
        }),
        &cancellation,
    )
    .await?;
    let session_id = thread
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Codex reviewer did not return a thread ID.".to_owned())?
        .to_owned();
    let turn = request(
        child,
        stdin,
        &mut stdout,
        3,
        "turn/start",
        json!({
            "threadId": session_id,
            "input": [{"type": "text", "text": prompt, "text_elements": []}],
            "cwd": workspace_path,
            "runtimeWorkspaceRoots": [workspace_path],
            "approvalPolicy": "never",
            "effort": "medium",
            "summary": "concise"
        }),
        &cancellation,
    )
    .await?;
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Codex reviewer did not return a turn ID.".to_owned())?
        .to_owned();

    let mut raw = None;
    loop {
        let message = tokio::select! {
            message = next_message(child, &mut stdout) => message?,
            () = cancellation.cancelled() => {
                let _ = write_message(stdin, &json!({
                    "id": 4,
                    "method": "turn/interrupt",
                    "params": {"threadId": session_id, "turnId": turn_id}
                })).await;
                return Err("Codex reviewer was canceled.".to_owned());
            }
        };
        let Some(message) = message else {
            return Err("Codex reviewer exited before completing its turn.".to_owned());
        };
        if handle_server_request(stdin, &message).await? {
            return Err("Codex reviewer requested user input.".to_owned());
        }
        let method = message.get("method").and_then(Value::as_str);
        let params = message.get("params").unwrap_or(&Value::Null);
        if params.get("threadId").and_then(Value::as_str) != Some(session_id.as_str()) {
            continue;
        }
        match method {
            Some("item/completed")
                if params.get("turnId").and_then(Value::as_str) == Some(turn_id.as_str()) =>
            {
                let item = params.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                    && item.get("phase").and_then(Value::as_str) == Some("final_answer")
                {
                    raw = item.get("text").and_then(Value::as_str).map(str::to_owned);
                }
            }
            Some("turn/completed") => {
                let turn = params.get("turn").unwrap_or(&Value::Null);
                if turn.get("id").and_then(Value::as_str) != Some(turn_id.as_str()) {
                    continue;
                }
                if turn.get("status").and_then(Value::as_str) == Some("failed") {
                    return Err("Codex reviewer turn failed.".to_owned());
                }
                return Ok(AgentApiReviewRunResult {
                    raw: raw.unwrap_or_else(|| {
                        "Codex completed without a final text result.".to_owned()
                    }),
                    session_id,
                });
            }
            _ => {}
        }
    }
}

async fn request(
    child: &mut Child,
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
    cancellation: &CancellationToken,
) -> Result<Value, String> {
    write_message(
        stdin,
        &json!({"id": id, "method": method, "params": params}),
    )
    .await?;
    let deadline = tokio::time::sleep(REQUEST_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        let message = tokio::select! {
            message = next_message(child, stdout) => message?,
            () = cancellation.cancelled() => return Err("Codex reviewer was canceled.".to_owned()),
            () = &mut deadline => {
                return Err(format!("Codex app-server timed out while handling {method}."));
            }
        };
        let Some(message) = message else {
            return Err("Codex app-server exited.".to_owned());
        };
        if handle_server_request(stdin, &message).await? {
            return Err("Codex reviewer requested user input.".to_owned());
        }
        if response_id(&message) != Some(id) {
            continue;
        }
        if message.get("error").is_some() {
            return Err("Codex reviewer request failed.".to_owned());
        }
        return message
            .get("result")
            .cloned()
            .ok_or_else(|| "Codex reviewer request failed.".to_owned());
    }
}

async fn handle_server_request(stdin: &mut ChildStdin, message: &Value) -> Result<bool, String> {
    let (Some(id), Some(method)) = (
        message.get("id").cloned(),
        message.get("method").and_then(Value::as_str),
    ) else {
        return Ok(false);
    };
    let user_input = method == "item/tool/requestUserInput";
    let result = if user_input {
        json!({"answers": {}})
    } else {
        json!({"decision": "decline"})
    };
    write_message(stdin, &json!({"id": id, "result": result})).await?;
    Ok(user_input)
}

async fn write_message(stdin: &mut ChildStdin, message: &Value) -> Result<(), String> {
    let encoded = serde_json::to_vec(message)
        .map_err(|_| "Codex reviewer request could not be encoded.".to_owned())?;
    stdin
        .write_all(&encoded)
        .await
        .map_err(|_| "Codex reviewer request could not be written.".to_owned())?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|_| "Codex reviewer request could not be written.".to_owned())
}

async fn next_message(
    child: &mut Child,
    stdout: &mut BufReader<ChildStdout>,
) -> Result<Option<Value>, String> {
    loop {
        let line = tokio::select! {
            biased;
            line = read_capped_line(stdout) => line?,
            status = child.wait() => {
                status.map_err(|_| "Codex reviewer process failed.".to_owned())?;
                return Err("Codex app-server exited.".to_owned());
            }
        };
        let Some(line) = line else {
            return Ok(None);
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Ok(message) = serde_json::from_slice::<Value>(&line)
            && message.is_object()
        {
            return Ok(Some(message));
        }
        // App-server diagnostics on stdout are ignored, never logged or shown.
    }
}

fn response_id(message: &Value) -> Option<u64> {
    if message.get("method").is_some() {
        return None;
    }
    let id = message.get("id")?;
    id.as_u64().or_else(|| id.as_str()?.parse().ok())
}

async fn shutdown(child: &mut Child) -> Result<(), String> {
    if child
        .try_wait()
        .map_err(|_| "Codex reviewer process cleanup failed.".to_owned())?
        .is_none()
    {
        let _ = child.kill().await;
    }
    child
        .wait()
        .await
        .map_err(|_| "Codex reviewer process cleanup failed.".to_owned())?;
    Ok(())
}

async fn read_capped_line(reader: &mut BufReader<ChildStdout>) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|_| "Codex reviewer output could not be read.".to_owned())?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if line.len() > JSON_LINE_LIMIT {
            return Err("Codex reviewer output exceeded its line limit.".to_owned());
        }
        if line.ends_with(b"\n") {
            if line.ends_with(b"\r\n") {
                line.truncate(line.len() - 2);
            } else {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

async fn discard_bounded(reader: impl AsyncRead + Unpin, cap: u64) {
    let mut reader = reader.take(cap);
    let mut buffer = [0_u8; 4096];
    while reader.read(&mut buffer).await.unwrap_or(0) != 0 {}
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        time::Duration,
    };

    use coterm_core::{AgentApiReviewRunResult, AgentApiReviewer};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{CodexAgentApiReviewer, reviewer_launch_config};

    const THREAD_ID: &str = "33333333-3333-4333-8333-333333333333";
    const APPROVED: &str =
        r#"{"verdict":"approved","summary":"ok","findings":[],"verification":[]}"#;

    fn settings() -> Value {
        json!({"proxyUrl": "http://127.0.0.1:8787"})
    }

    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    fn final_messages() -> &'static str {
        r#"  printf '%s\n' '{"method":"item/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn","item":{"type":"agentMessage","id":"answer","phase":"final_answer","text":"{\"verdict\":\"approved\",\"summary\":\"ok\",\"findings\":[],\"verification\":[]}"}}}'
  printf '%s\n' '{"method":"turn/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turn":{"id":"review-turn","status":"completed","error":null}}}'
"#
    }

    fn fake_codex(root: &Path, mode: &str) -> (PathBuf, PathBuf) {
        let executable = root.join("codex");
        let log = root.join("observed.log");
        let script = r#"#!/bin/sh
printf 'pid=%s\ncwd=%s\nargs=%s\ntoken=%s\nleaked=%s\n' "$$" "$PWD" "$*" "$GLM_API_KEY" "${OPENAI_API_KEY-unset}" > __COTERM_LOG__
trap 'exit 0' TERM INT
while IFS= read -r line; do
  printf '%s\n' "$line" >> __COTERM_LOG__
  case "$line" in
    *'"method":"initialize"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf 'not protocol json\n'
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"thread":{"id":"33333333-3333-4333-8333-333333333333"}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"turn":{"id":"review-turn"}}}\n' "$id"
      case __COTERM_MODE__ in
        approval)
          printf '{"id":99,"method":"item/commandExecution/requestApproval","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn"}}\n'
          IFS= read -r response; printf '%s\n' "$response" >> __COTERM_LOG__
          __FINAL_MESSAGES__
          ;;
        input)
          printf '{"id":99,"method":"item/tool/requestUserInput","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn"}}\n'
          IFS= read -r response; printf '%s\n' "$response" >> __COTERM_LOG__
          while :; do sleep 1; done
          ;;
        stall)
          while IFS= read -r interruption; do
            printf '%s\n' "$interruption" >> __COTERM_LOG__
            case "$interruption" in *'"method":"turn/interrupt"'*) exit 0;; esac
          done
          ;;
        failed)
          printf '{"method":"turn/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turn":{"id":"review-turn","status":"failed","error":{"message":"private detail"}}}}\n'
          ;;
        *)
          printf '%s\n' '{"method":"item/completed","params":{"threadId":"other-thread","turnId":"review-turn","item":{"type":"agentMessage","id":"wrong","phase":"final_answer","text":"ignored"}}}'
          printf '%s\n' '{"method":"item/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn","item":{"type":"commandExecution","id":"command","command":"do-not-run"}}}'
          printf '%s\n' '{"method":"item/completed","params":{"threadId":"33333333-3333-4333-8333-333333333333","turnId":"review-turn","item":{"type":"agentMessage","id":"progress","phase":"commentary","text":"not final"}}}'
          __FINAL_MESSAGES__
          ;;
      esac
      ;;
  esac
done
"#
        .replace("__COTERM_LOG__", &shell_quote(log.to_str().unwrap()))
        .replace("__COTERM_MODE__", &shell_quote(mode))
        .replace("__FINAL_MESSAGES__", final_messages());
        fs::write(&executable, script).unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&executable, permissions).unwrap();
        (executable, log)
    }

    async fn review(
        root: &TempDir,
        mode: &str,
        cancellation: CancellationToken,
    ) -> (Result<AgentApiReviewRunResult, String>, PathBuf) {
        let (executable, log) = fake_codex(root.path(), mode);
        let reviewer = CodexAgentApiReviewer::with_test_settings(executable, settings());
        let workspace = root.path().join("work tree");
        fs::create_dir(&workspace).unwrap();
        let result = reviewer
            .run_workflow_review(
                workspace.to_str().unwrap(),
                "review 'quoted' data\nsecond line",
                cancellation,
            )
            .await;
        (result, log)
    }

    #[test]
    fn codex_app_server_agent_api_reviewer_arguments_match_local_main_golden() {
        let config = reviewer_launch_config(&settings()).unwrap();
        assert_eq!(
            config.args,
            [
                "app-server",
                "--listen",
                "stdio://",
                "-c",
                "model_provider=\"glm\"",
                "-c",
                "model=\"my-glm-flash\"",
                "-c",
                "model_context_window=170000",
                "-c",
                "model_max_output_tokens=32768",
                "-c",
                "model_auto_compact_token_limit=150000",
                "-c",
                "model_auto_compact_token_limit_scope=\"total\"",
                "-c",
                "model_reasoning_effort=\"high\"",
                "-c",
                "model_providers.glm.name=\"GLM Local Flash\"",
                "-c",
                "model_providers.glm.base_url=\"http://127.0.0.1:8787/v1\"",
                "-c",
                "model_providers.glm.env_key=\"GLM_API_KEY\"",
                "-c",
                "model_providers.glm.wire_api=\"responses\"",
            ]
        );
        assert_eq!(
            config.environment.get("GLM_API_KEY").map(String::as_str),
            Some("coterm-local-dev")
        );
        assert!(!config.environment.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn codex_app_server_agent_api_reviewer_rejects_external_custom_base_url() {
        let settings = json!({
            "proxyUrl": "http://127.0.0.1:8787",
            "customProfiles": {"codex-local-main": {"baseUrl": "https://paid.example.com"}}
        });
        assert_eq!(
            reviewer_launch_config(&settings).err().unwrap(),
            "Codex reviewer requires an explicit loopback proxy URL."
        );
    }

    #[tokio::test]
    async fn codex_app_server_agent_api_reviewer_enforces_read_only_and_returns_final_message() {
        let root = TempDir::new().unwrap();
        let (result, log) = review(&root, "success", CancellationToken::new()).await;
        assert_eq!(
            result.unwrap(),
            AgentApiReviewRunResult {
                raw: APPROVED.into(),
                session_id: THREAD_ID.into()
            }
        );
        let observed = fs::read_to_string(log).unwrap();
        assert!(
            observed.contains("args=app-server --listen stdio://"),
            "{observed}"
        );
        assert!(
            observed.contains("token=coterm-local-dev\nleaked=unset\n"),
            "{observed}"
        );
        let messages = observed
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        let message = |method: &str| {
            messages
                .iter()
                .find(|message| message.get("method").and_then(Value::as_str) == Some(method))
                .unwrap_or_else(|| panic!("missing {method}: {observed}"))
        };
        assert_eq!(
            message("initialize").pointer("/params/clientInfo/name"),
            Some(&json!("ai-terminal"))
        );
        assert_eq!(
            message("initialize").pointer("/params/capabilities/optOutNotificationMethods"),
            Some(&json!(["item/agentMessage/delta"]))
        );
        assert!(messages.iter().any(|message| message.get("method").and_then(Value::as_str) == Some("initialized")));
        let workspace = root.path().join("work tree");
        let thread = message("thread/start");
        assert_eq!(
            thread.pointer("/params/cwd"),
            Some(&json!(workspace.to_str().unwrap()))
        );
        assert_eq!(
            thread.pointer("/params/runtimeWorkspaceRoots"),
            Some(&json!([workspace.to_str().unwrap()]))
        );
        assert_eq!(
            thread.pointer("/params/approvalPolicy"),
            Some(&json!("never"))
        );
        assert_eq!(thread.pointer("/params/sandbox"), Some(&json!("read-only")));
        assert_eq!(thread.pointer("/params/threadSource"), Some(&json!("user")));
        let turn = message("turn/start");
        assert_eq!(
            turn.pointer("/params/cwd"),
            Some(&json!(workspace.to_str().unwrap()))
        );
        assert_eq!(
            turn.pointer("/params/runtimeWorkspaceRoots"),
            Some(&json!([workspace.to_str().unwrap()]))
        );
        assert_eq!(
            turn.pointer("/params/approvalPolicy"),
            Some(&json!("never"))
        );
        assert_eq!(turn.pointer("/params/effort"), Some(&json!("medium")));
        assert_eq!(turn.pointer("/params/summary"), Some(&json!("concise")));
        assert_eq!(turn.pointer("/params/input/0/type"), Some(&json!("text")));
        assert_eq!(
            turn.pointer("/params/input/0/text"),
            Some(&json!("review 'quoted' data\nsecond line"))
        );
        assert_eq!(
            turn.pointer("/params/input/0/text_elements"),
            Some(&json!([]))
        );
    }

    #[tokio::test]
    async fn codex_app_server_agent_api_reviewer_declines_approval_requests() {
        let root = TempDir::new().unwrap();
        let (result, log) = review(&root, "approval", CancellationToken::new()).await;
        assert_eq!(result.unwrap().raw, APPROVED);
        let observed = fs::read_to_string(log).unwrap();
        assert!(
            observed.contains(r#""id":99,"result":{"decision":"decline"}"#),
            "{observed}"
        );
    }

    #[tokio::test]
    async fn codex_app_server_agent_api_reviewer_rejects_user_input_after_empty_response() {
        let root = TempDir::new().unwrap();
        let (result, _) = review(&root, "input", CancellationToken::new()).await;
        assert_eq!(result.unwrap_err(), "Codex reviewer requested user input.");
    }

    #[tokio::test]
    async fn codex_app_server_agent_api_reviewer_rejects_failed_turn_without_leaking_stderr() {
        let root = TempDir::new().unwrap();
        let (result, _) = review(&root, "failed", CancellationToken::new()).await;
        assert_eq!(result.unwrap_err(), "Codex reviewer turn failed.");
    }

    #[tokio::test]
    async fn codex_app_server_agent_api_reviewer_cancellation_interrupts_kills_and_reaps_child() {
        let root = TempDir::new().unwrap();
        let (_, log) = fake_codex(root.path(), "stall");
        fs::create_dir(root.path().join("work tree")).unwrap();
        let cancellation = CancellationToken::new();
        let task = tokio::spawn({
            let root_path = root.path().to_owned();
            let cancellation = cancellation.clone();
            async move {
                let reviewer =
                    CodexAgentApiReviewer::with_test_settings(root_path.join("codex"), settings());
                reviewer
                    .run_workflow_review(
                        root_path.join("work tree").to_str().unwrap(),
                        "stall",
                        cancellation,
                    )
                    .await
            }
        });
        for _ in 0..100 {
            if fs::read_to_string(&log)
                .unwrap_or_default()
                .contains("turn/start")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancellation.cancel();
        assert_eq!(
            task.await.unwrap().unwrap_err(),
            "Codex reviewer was canceled."
        );
        let observed = fs::read_to_string(log).unwrap();
        let pid = observed
            .lines()
            .next()
            .unwrap()
            .strip_prefix("pid=")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "reviewer child {pid} survived cancellation"
        );
    }
}
