//! One-run-per-child Claude Agent SDK transport.
//!
//! The Node sidecar is required only for `query()` + `canUseTool`: plain CLI
//! JSON-lines has no equivalent approval/input callback channel. SDK business
//! records still pass through the same normalizer as direct CLI records.

use std::{path::Path, process::ExitStatus};

use coterm_core::{ProviderApprovalDecision, ProviderInputFuture, ProviderInteractionBroker};
use tokio::{process::ChildStdin, sync::Mutex as AsyncMutex, time::Instant};

use super::*;

const SDK_LINE_LIMIT: usize = 1_000_000;
const SDK_CANCEL_GRACE: Duration = Duration::from_secs(8);
type SharedStdin = Arc<AsyncMutex<ChildStdin>>;

pub(super) struct SdkConfiguration {
    pub(super) broker: Arc<dyn ProviderInteractionBroker>,
    pub(super) node_executable: PathBuf,
    pub(super) script_path: PathBuf,
}

impl SdkConfiguration {
    pub(super) fn new(broker: Arc<dyn ProviderInteractionBroker>) -> Self {
        Self {
            broker,
            node_executable: PathBuf::from("node"),
            script_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../tools/claude-agent-sdk-sidecar.mjs"),
        }
    }
}

pub(super) async fn run(
    adapter: &ClaudeAdapter,
    context: ProviderRunContext,
) -> ProviderResult<ProviderRunResult> {
    let configuration = adapter
        .sdk
        .as_ref()
        .expect("SDK configuration is checked before dispatch");
    let session_id = context
        .native_session_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let options = sdk_options(&context, &adapter.executable(), &session_id);
    let environment = sanitized_child_environment(std::env::vars());
    let mut command = Command::new(&configuration.node_executable).no_console_window();
    command
        .arg(&configuration.script_path)
        .current_dir(&context.workspace_path)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command.spawn().map_err(|error| {
        ProviderError::new(ProviderErrorCode::NotInstalled, safe_error_message(error))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| protocol_error("Claude Agent SDK stdin is unavailable."))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| protocol_error("Claude Agent SDK stdout is unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| protocol_error("Claude Agent SDK stderr is unavailable."))?;

    let run_id = Uuid::new_v4().to_string();
    let child = Arc::new(Mutex::new(child));
    lock(&adapter.running).insert(run_id.clone(), Arc::clone(&child));
    let stdin = Arc::new(AsyncMutex::new(stdin));
    let start = json!({
        "type": "start",
        "runId": run_id,
        "prompt": build_prompt(&context),
        "options": options,
    });
    if let Err(error) = write_sdk_message(&stdin, &start).await {
        let _ = lock(&child).start_kill();
        let _ = wait_for_exit(&child, &tokio_util::sync::CancellationToken::new()).await;
        lock(&adapter.running).remove(&run_id);
        return Err(error);
    }

    let mut line_task = tokio::spawn(process_sdk_stdout(
        stdout,
        Arc::clone(&stdin),
        Arc::clone(&configuration.broker),
        context.clone(),
        run_id.clone(),
    ));
    let stderr_task = tokio::spawn(capture_stderr(stderr));
    let status = wait_for_sdk_exit(&child, &stdin, &run_id, &context.cancellation).await;
    let outcome = match status {
        Ok(status) => {
            // A dead sidecar cannot receive a later interaction.resolve. Give an
            // already-buffered error/result a short drain window, but never let a
            // pending broker turn outlive its child indefinitely.
            let outcome =
                match tokio::time::timeout(Duration::from_millis(100), &mut line_task).await {
                    Ok(Ok(outcome)) => Some(outcome),
                    Ok(Err(error)) => Some(Err(protocol_error(format!(
                        "Claude Agent SDK stream task failed: {error}"
                    )))),
                    Err(_) => {
                        line_task.abort();
                        let _ = line_task.await;
                        None
                    }
                };
            let stderr = join_stderr_task(stderr_task).await;
            Ok((status, outcome, stderr))
        }
        Err(error) => {
            line_task.abort();
            stderr_task.abort();
            Err(error)
        }
    };
    stdin.lock().await.shutdown().await.ok();
    lock(&adapter.running).remove(&run_id);

    if context.cancellation.is_cancelled() {
        return Err(cancelled());
    }
    let (status, outcome, stderr) = outcome?;
    let outcome = match outcome {
        Some(Ok(outcome)) => Some(outcome),
        Some(Err(error)) => return Err(error),
        None => None,
    };
    if !status.success() {
        let code = status
            .code()
            .map_or_else(|| "null".to_owned(), |code| code.to_string());
        let captured = stderr.text();
        let message = if captured.is_empty() {
            format!("Claude Agent SDK sidecar exited with code {code}.")
        } else {
            captured
        };
        return Err(classify_claude_error(&message));
    }
    let outcome = outcome.ok_or_else(|| {
        protocol_error("Claude Agent SDK stream did not finish after child exit.")
    })?;
    Ok(ProviderRunResult {
        native_session_id: if context.ephemeral || outcome.actual_session_id.is_empty() {
            None
        } else {
            Some(outcome.actual_session_id)
        },
        final_text: if outcome.final_text.is_empty() {
            EMPTY_FINAL_TEXT.to_owned()
        } else {
            outcome.final_text
        },
        token_usage: outcome.token_usage,
    })
}

pub(super) fn sdk_options(
    context: &ProviderRunContext,
    executable: &Path,
    session_id: &str,
) -> Value {
    let mut options = Map::new();
    options.insert(
        "cwd".to_owned(),
        json!(context.workspace_path.to_string_lossy()),
    );
    options.insert("includePartialMessages".to_owned(), json!(true));
    options.insert(
        "pathToClaudeCodeExecutable".to_owned(),
        json!(executable.to_string_lossy()),
    );
    options.insert(
        "permissionMode".to_owned(),
        json!(match context.permission_preset {
            coterm_core::ProviderPermissionPreset::Trusted => "acceptEdits",
            coterm_core::ProviderPermissionPreset::Ask => "default",
        }),
    );
    if let Some(model) = context
        .claude_model
        .filter(|model| *model != ClaudeModel::Default)
        .and_then(ClaudeModel::as_arg)
    {
        options.insert("model".to_owned(), json!(model));
    }
    if let Some(native_session_id) = &context.native_session_id {
        options.insert("resume".to_owned(), json!(native_session_id));
    } else {
        options.insert("sessionId".to_owned(), json!(session_id));
    }
    if context.native_workflow {
        options.insert("allowedTools".to_owned(), json!(["Workflow"]));
    }
    Value::Object(options)
}

async fn process_sdk_stdout(
    stdout: ChildStdout,
    stdin: SharedStdin,
    broker: Arc<dyn ProviderInteractionBroker>,
    context: ProviderRunContext,
    run_id: String,
) -> ProviderResult<LineOutcome> {
    let mut stdout = BufReader::new(stdout);
    let mut tools = ClaudeToolCorrelator::default();
    let mut outcome = LineOutcome {
        actual_session_id: context.native_session_id.clone().unwrap_or_default(),
        final_text: String::new(),
        token_usage: None,
    };
    loop {
        let Some(line) = read_sdk_line(&mut stdout).await? else {
            return Err(protocol_error(
                "Claude Agent SDK sidecar exited before its final result.",
            ));
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let message = serde_json::from_slice::<Value>(&line)
            .map_err(|_| protocol_error("Claude Agent SDK emitted invalid NDJSON."))?;
        let message = message
            .as_object()
            .ok_or_else(|| protocol_error("Claude Agent SDK emitted a non-object message."))?;
        if message.get("runId").and_then(Value::as_str) != Some(run_id.as_str()) {
            return Err(protocol_error(
                "Claude Agent SDK returned the wrong run ID.",
            ));
        }
        match message.get("type").and_then(Value::as_str) {
            Some("record") => {
                let record = message
                    .get("record")
                    .and_then(Value::as_object)
                    .ok_or_else(|| protocol_error("Claude Agent SDK record is invalid."))?;
                normalize_claude_record(record, &context, &mut tools).await?;
            }
            Some("approval.request") => {
                let resolution = resolve_approval(&broker, &context, message).await?;
                write_interaction_resolution(&stdin, &run_id, message, resolution).await?;
            }
            Some("input.request") => {
                let resolution = resolve_input(&broker, &context, message).await?;
                write_interaction_resolution(&stdin, &run_id, message, resolution).await?;
            }
            Some("result") => {
                outcome.actual_session_id = message
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                outcome.final_text = message
                    .get("finalText")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                outcome.token_usage = message.get("usage").and_then(|usage| {
                    usage.as_object().map(|usage| ProviderTokenUsage {
                        input: numeric_value(usage.get("input_tokens"), 0.0),
                        output: numeric_value(usage.get("output_tokens"), 0.0),
                        context_window: None,
                    })
                });
                return Ok(outcome);
            }
            Some("error") => {
                if message.get("cancelled").and_then(Value::as_bool) == Some(true)
                    && context.cancellation.is_cancelled()
                {
                    return Err(cancelled());
                }
                return Err(classify_claude_error(&safe_error_message(
                    message
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Claude Agent SDK run failed."),
                )));
            }
            _ => return Err(protocol_error("Unknown Claude Agent SDK message type.")),
        }
    }
}

pub(super) async fn resolve_approval(
    broker: &Arc<dyn ProviderInteractionBroker>,
    context: &ProviderRunContext,
    message: &Map<String, Value>,
) -> ProviderResult<Value> {
    let tool_name = required_text(message, "toolName")?;
    let input = required_object(message, "input")?.clone();
    if context.cancellation.is_cancelled() {
        return Ok(deny_permission("cancelled"));
    }
    let options = object_field(message.get("options"));
    let (request_id, decision) = broker.request_approval();
    emit(
        context,
        EventType::ApprovalRequested,
        options
            .and_then(|options| options.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Claude wants to use {tool_name}.")),
        json!({
            "requestId": request_id,
            "name": tool_name,
            "input": input,
            "toolUseId": options.and_then(|options| options.get("toolUseId")).cloned().unwrap_or(Value::Null),
        }),
    )
    .await?;
    let decision = await_approval(decision, &context.cancellation).await;
    emit(
        context,
        EventType::ApprovalResolved,
        if matches!(
            decision,
            Some(ProviderApprovalDecision::Accept | ProviderApprovalDecision::AcceptForSession)
        ) {
            "Claude approval granted."
        } else {
            "Claude approval declined."
        },
        json!({
            "requestId": request_id,
            "decision": decision.map_or("cancel", |decision| match decision {
                ProviderApprovalDecision::Accept => "accept",
                ProviderApprovalDecision::AcceptForSession => "acceptForSession",
                ProviderApprovalDecision::Decline => "decline",
                ProviderApprovalDecision::Cancel => "cancel",
            }),
        }),
    )
    .await?;
    match decision {
        Some(ProviderApprovalDecision::Accept | ProviderApprovalDecision::AcceptForSession) => {
            let mut resolution = Map::new();
            resolution.insert("behavior".to_owned(), json!("allow"));
            resolution.insert("updatedInput".to_owned(), Value::Object(input));
            if decision == Some(ProviderApprovalDecision::AcceptForSession)
                && let Some(suggestions) = options
                    .and_then(|options| options.get("suggestions"))
                    .filter(|suggestions| !suggestions.is_null())
            {
                resolution.insert("updatedPermissions".to_owned(), suggestions.clone());
            }
            Ok(Value::Object(resolution))
        }
        None => Ok(deny_permission("cancelled")),
        Some(ProviderApprovalDecision::Decline | ProviderApprovalDecision::Cancel) => {
            Ok(deny_permission("The user declined this tool request."))
        }
    }
}

pub(super) async fn resolve_input(
    broker: &Arc<dyn ProviderInteractionBroker>,
    context: &ProviderRunContext,
    message: &Map<String, Value>,
) -> ProviderResult<Value> {
    let input = required_object(message, "input")?;
    if context.cancellation.is_cancelled() {
        return Ok(deny_permission("cancelled"));
    }
    let (request_id, answers) = broker.request_input();
    emit(
        context,
        EventType::UserInputRequested,
        "Claude needs your input.",
        json!({"requestId": request_id, "questions": claude_questions(input)}),
    )
    .await?;
    let answers = await_input(answers, &context.cancellation).await;
    let answered = answers.as_ref().is_some_and(Option::is_some);
    emit(
        context,
        EventType::UserInputResolved,
        if answered {
            "Claude received your input."
        } else {
            "Claude input request was cancelled."
        },
        json!({"requestId": request_id}),
    )
    .await?;
    if let Some(Some(answers)) = answers {
        Ok(json!({
            "behavior": "allow",
            "updatedInput": claude_question_result(input, &answers),
        }))
    } else {
        Ok(deny_permission("cancelled"))
    }
}

async fn await_approval(
    decision: coterm_core::ProviderApprovalFuture,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Option<ProviderApprovalDecision> {
    tokio::select! {
        decision = decision => Some(decision),
        () = cancellation.cancelled() => None,
    }
}

async fn await_input(
    answers: ProviderInputFuture,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Option<Option<coterm_core::ProviderUserInputAnswers>> {
    tokio::select! {
        answers = answers => Some(answers),
        () = cancellation.cancelled() => None,
    }
}

fn deny_permission(message: &str) -> Value {
    json!({"behavior": "deny", "message": message})
}

async fn write_interaction_resolution(
    stdin: &SharedStdin,
    run_id: &str,
    request: &Map<String, Value>,
    resolution: Value,
) -> ProviderResult<()> {
    let request_id = required_text(request, "requestId")?;
    write_sdk_message(
        stdin,
        &json!({
            "type": "interaction.resolve",
            "runId": run_id,
            "requestId": request_id,
            "resolution": resolution,
        }),
    )
    .await
}

async fn write_sdk_message(stdin: &SharedStdin, message: &Value) -> ProviderResult<()> {
    let encoded = serde_json::to_vec(message)
        .map_err(|_| protocol_error("Claude Agent SDK message could not be encoded."))?;
    let mut stdin = stdin.lock().await;
    stdin.write_all(&encoded).await.map_err(|error| {
        ProviderError::new(ProviderErrorCode::Protocol, safe_error_message(error))
    })?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|error| ProviderError::new(ProviderErrorCode::Protocol, safe_error_message(error)))
}

async fn wait_for_sdk_exit(
    child: &SharedChild,
    stdin: &SharedStdin,
    run_id: &str,
    cancellation: &tokio_util::sync::CancellationToken,
) -> ProviderResult<ExitStatus> {
    let mut kill_at = None;
    loop {
        if let Some(status) = lock(child).try_wait().map_err(|error| {
            ProviderError::new(ProviderErrorCode::Unknown, safe_error_message(error))
        })? {
            return Ok(status);
        }
        if cancellation.is_cancelled() && kill_at.is_none() {
            let _ = write_sdk_message(stdin, &json!({"type": "cancel", "runId": run_id})).await;
            kill_at = Some(Instant::now() + SDK_CANCEL_GRACE);
        }
        if kill_at.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = lock(child).start_kill();
        }
        tokio::select! {
            () = cancellation.cancelled(), if kill_at.is_none() => {},
            () = tokio::time::sleep(Duration::from_millis(5)) => {},
        }
    }
}

async fn read_sdk_line(reader: &mut BufReader<ChildStdout>) -> ProviderResult<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(|error| {
            ProviderError::new(ProviderErrorCode::Unknown, safe_error_message(error))
        })?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        if line.len() + length > SDK_LINE_LIMIT {
            return Err(protocol_error(
                "Claude Agent SDK message exceeded the 1,000,000-byte limit.",
            ));
        }
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

fn required_text<'a>(message: &'a Map<String, Value>, field: &str) -> ProviderResult<&'a str> {
    message
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| protocol_error(format!("Claude Agent SDK {field} is invalid.")))
}

fn required_object<'a>(
    message: &'a Map<String, Value>,
    field: &str,
) -> ProviderResult<&'a Map<String, Value>> {
    message
        .get(field)
        .and_then(Value::as_object)
        .ok_or_else(|| protocol_error(format!("Claude Agent SDK {field} is invalid.")))
}
