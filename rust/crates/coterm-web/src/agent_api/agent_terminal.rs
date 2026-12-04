use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::{
    AGENT_OWNED_TERMINAL_IDS, AgentApiService, json_ok_raw, json_response_raw, string_error_raw,
};
use crate::server::{WebOperationError, WebOperationOutcome};

const MAX_TERMINALS: usize = 12;
const MAX_BODY_UTF16: usize = 1_000_000;

pub(super) async fn create(
    service: &AgentApiService,
    body: &str,
    settings: &Value,
) -> axum::response::Response {
    let parsed = match parse_body(body, true) {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let Some(project_id) = parsed
        .get("projectId")
        .and_then(Value::as_str)
        .filter(|project_id| !project_id.is_empty())
    else {
        return string_error_raw(
            StatusCode::BAD_REQUEST,
            "Field 'projectId' must be a non-empty string.",
        );
    };
    let agent_profile = parsed
        .get("agentProfile")
        .and_then(Value::as_str)
        .filter(|profile| !profile.is_empty());
    let launch = parsed.get("launch") != Some(&Value::Bool(false)) && agent_profile.is_some();
    let task = parsed
        .get("task")
        .and_then(Value::as_str)
        .filter(|task| !task.trim().is_empty());
    let resume_session_id = parsed
        .get("resumeSessionId")
        .and_then(Value::as_str)
        .filter(|session_id| !session_id.is_empty());
    let label = match terminal_label(parsed.get("label")) {
        Ok(label) => label,
        Err(response) => return *response,
    };
    let supported_profiles = service
        .launch_provider
        .as_ref()
        .map(|provider| provider.supported_profiles(settings))
        .unwrap_or_default();
    if let Some(profile) = agent_profile
        && !supported_profiles
            .iter()
            .any(|supported| supported == profile)
    {
        return json_response_raw(
            StatusCode::BAD_REQUEST,
            json!({
                "ok": false,
                "error": format!(
                    "Unsupported agentProfile. Use one of: {}.",
                    supported_profiles.join(", ")
                ),
                "supportedAgentProfiles": supported_profiles,
            }),
        );
    }

    let before = match call(service, "getDockLayout", Vec::new()).await {
        Ok(Some(layout)) if !layout.is_null() => layout,
        Ok(_) => {
            return string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Dock layout unavailable.",
            );
        }
        Err(error) => return create_error(error),
    };
    let Some(before_tiles) = before.get("tiles").and_then(Value::as_array) else {
        return string_error_raw(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create terminal.",
        );
    };
    if before_tiles.len() >= MAX_TERMINALS {
        let mut response = json!({
            "ok": false,
            "error": format!("The dock is full (max {MAX_TERMINALS} terminals)."),
        });
        insert_capacity(&mut response, before_tiles.len(), Value::Null);
        return json_response_raw(StatusCode::CONFLICT, response);
    }

    let mut open_input = Map::new();
    open_input.insert("projectId".to_owned(), json!(project_id));
    if let Some(label) = label {
        open_input.insert("label".to_owned(), label);
    }
    let layout = match call(service, "openTile", vec![Value::Object(open_input)]).await {
        Ok(Some(layout)) => layout,
        Ok(None) => {
            return string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create terminal.",
            );
        }
        Err(error) => return create_error(error),
    };
    let Some(terminal_id) = layout
        .get("selectedTerminalId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return string_error_raw(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create terminal.",
        );
    };
    set_owned(&terminal_id, true);
    if let Err(error) = call(
        service,
        "markTerminalAgentOwned",
        vec![json!({"terminalId":terminal_id})],
    )
    .await
    {
        return create_failed(service, &terminal_id, create_error(error)).await;
    }
    if let Some(profile) = agent_profile
        && let Err(error) = call(
            service,
            "markTerminalAgent",
            vec![json!({"terminalId":terminal_id,"agentProfile":profile})],
        )
        .await
    {
        return create_failed(service, &terminal_id, create_error(error)).await;
    }

    let dock = match service.list_dock_terminals().await {
        Ok(dock) => dock,
        Err(()) => {
            return create_failed(
                service,
                &terminal_id,
                string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Dock layout unavailable.",
                ),
            )
            .await;
        }
    };
    let Some(terminal) = dock
        .terminals
        .iter()
        .find(|terminal| terminal.get("id").and_then(Value::as_str) == Some(&terminal_id))
        .cloned()
    else {
        return create_failed(
            service,
            &terminal_id,
            string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Created terminal is not available.",
            ),
        )
        .await;
    };

    let mut launched = false;
    if launch {
        let command = match (agent_profile, service.launch_provider.as_ref()) {
            (Some(profile), Some(provider)) => match provider.build_command(
                profile,
                terminal.get("cwd").and_then(Value::as_str).unwrap_or(""),
                task,
                resume_session_id,
                settings,
            ) {
                Ok(command) => command,
                Err(message) => {
                    return create_failed(
                        service,
                        &terminal_id,
                        string_error_raw_owned(StatusCode::INTERNAL_SERVER_ERROR, message),
                    )
                    .await;
                }
            },
            (Some(_), None) => {
                return create_failed(
                    service,
                    &terminal_id,
                    string_error_raw(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Terminal launch unavailable.",
                    ),
                )
                .await;
            }
            (None, _) => None,
        };
        if let Some(command) = command {
            let input = json!({
                "terminalId": terminal_id,
                "data": format!("{command}\r"),
                "source": "automation",
                "waitForShellReady": true,
            });
            match call(service, "writeTerminal", vec![input]).await {
                Ok(Some(_)) => launched = true,
                Ok(None) => {
                    return create_failed(
                        service,
                        &terminal_id,
                        string_error_raw(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Terminal input unavailable.",
                        ),
                    )
                    .await;
                }
                Err(error) => {
                    return create_failed(service, &terminal_id, create_error(error)).await;
                }
            }
        }
    }

    let terminal_count = layout
        .get("tiles")
        .and_then(Value::as_array)
        .map_or(before_tiles.len() + 1, Vec::len);
    let mut response = json!({
        "ok": true,
        "terminal": terminal,
        "selectedTerminalId": terminal_id,
        "launched": launched,
        "supportedAgentProfiles": supported_profiles,
    });
    insert_capacity(&mut response, terminal_count, json!(terminal_id));
    json_ok_raw(response)
}

pub(super) async fn input(
    service: &AgentApiService,
    terminal_id: &str,
    body: &str,
) -> axum::response::Response {
    let parsed = match parse_body(body, false) {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let Some(data) = parsed
        .get("data")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
    else {
        return string_error_raw(
            StatusCode::BAD_REQUEST,
            "Field 'data' must be a non-empty string.",
        );
    };
    if data.encode_utf16().count() > MAX_BODY_UTF16 {
        return string_error_raw(StatusCode::PAYLOAD_TOO_LARGE, "Input too large.");
    }
    let mutation_id = match parsed.get("clientMutationId") {
        None => None,
        Some(Value::String(id)) if valid_mutation_uuid(id) => Some(id.as_str()),
        _ => {
            return string_error_raw(
                StatusCode::BAD_REQUEST,
                "Field 'clientMutationId' must be a UUID.",
            );
        }
    };
    let data = if parsed.get("enter") == Some(&Value::Bool(true)) {
        format!("{data}\r")
    } else {
        data.to_owned()
    };
    let mut write = json!({
        "terminalId": terminal_id,
        "data": data,
        "source": "automation",
    });
    if let Some(mutation_id) = mutation_id {
        write["clientMutationId"] = json!(mutation_id);
    }
    match call(service, "writeTerminal", vec![write]).await {
        Ok(result) => json_ok_raw(json!({
            "deduped": result
                .and_then(|result| result.get("status").cloned())
                .and_then(|status| status.as_str().map(str::to_owned))
                .as_deref()
                == Some("deduped"),
        })),
        Err(error)
            if error.code() == Some("TERMINAL_MUTATION_CONFLICT")
                || error.to_string()
                    == "The terminal mutation ID was already used for different input." =>
        {
            json_response_raw(
                StatusCode::CONFLICT,
                json!({"ok":false,"error":error.to_string(),"code":"mutation_conflict"}),
            )
        }
        Err(error)
            if matches!(error.code(), Some("TERMINAL_NOT_FOUND" | "TERMINAL_EXITED"))
                || error.to_string().contains("exited")
                || error.to_string().contains("not found") =>
        {
            json_response_raw(
                StatusCode::CONFLICT,
                json!({"ok":false,"error":error.to_string()}),
            )
        }
        Err(_) => string_error_raw(StatusCode::INTERNAL_SERVER_ERROR, "Write failed."),
    }
}

pub(super) async fn close(
    service: &AgentApiService,
    terminal_id: &str,
    body: &str,
) -> axum::response::Response {
    let parsed = match parse_body(body, true) {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let allow_user_terminal = parsed.get("allowUserTerminal") == Some(&Value::Bool(true));
    let layout = match call(service, "getDockLayout", Vec::new()).await {
        Ok(Some(layout)) if !layout.is_null() => layout,
        Ok(_) => {
            return string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Dock layout unavailable.",
            );
        }
        Err(error) => return close_error(error),
    };
    let Some(tiles) = layout.get("tiles").and_then(Value::as_array) else {
        return string_error_raw(StatusCode::INTERNAL_SERVER_ERROR, "Close failed.");
    };
    if !tiles
        .iter()
        .any(|tile| tile.get("terminalId").and_then(Value::as_str) == Some(terminal_id))
    {
        return string_error_raw(StatusCode::NOT_FOUND, "Terminal not in dock.");
    }
    if !is_owned(terminal_id) && !allow_user_terminal {
        return json_response_raw(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "error": "Refusing to close a user-opened terminal without explicit approval.",
                "needsUserApproval": true,
            }),
        );
    }
    let next_layout = match call(
        service,
        "closeTile",
        vec![json!({"terminalId":terminal_id})],
    )
    .await
    {
        Ok(next_layout) => next_layout,
        Err(error) => return close_error(error),
    };
    set_owned(terminal_id, false);
    let terminal_count = next_layout
        .as_ref()
        .and_then(|layout| layout.get("tiles"))
        .and_then(Value::as_array)
        .map_or_else(|| tiles.len().saturating_sub(1), Vec::len);
    let selected_terminal_id = next_layout
        .as_ref()
        .and_then(|layout| layout.get("selectedTerminalId"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut response = json!({"ok":true});
    insert_capacity(&mut response, terminal_count, selected_terminal_id);
    json_ok_raw(response)
}

async fn call(
    service: &AgentApiService,
    method: &str,
    args: Vec<Value>,
) -> Result<Option<Value>, WebOperationError> {
    let Some(operations) = &service.operations else {
        return Ok(None);
    };
    match operations.call(method, args).await {
        Ok(WebOperationOutcome::Value(value)) => Ok(Some(value)),
        Ok(WebOperationOutcome::Undefined | WebOperationOutcome::Unavailable) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn create_failed(
    service: &AgentApiService,
    terminal_id: &str,
    response: axum::response::Response,
) -> axum::response::Response {
    set_owned(terminal_id, false);
    let _ = call(
        service,
        "closeTile",
        vec![json!({"terminalId":terminal_id})],
    )
    .await;
    response
}

fn create_error(error: WebOperationError) -> axum::response::Response {
    let message = error.to_string();
    let status = if message.contains("full") {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    string_error_raw_owned(status, message)
}

fn close_error(error: WebOperationError) -> axum::response::Response {
    let message = error.to_string();
    let status = if message.contains("not found") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    string_error_raw_owned(status, message)
}

fn string_error_raw_owned(status: StatusCode, message: String) -> axum::response::Response {
    json_response_raw(status, json!({"ok":false,"error":message}))
}

fn parse_body(body: &str, empty_is_object: bool) -> Result<Value, Box<axum::response::Response>> {
    if empty_is_object && body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(body)
        .map(crate::server::normalize_javascript_numbers)
        .map_err(|_| Box::new(string_error_raw(StatusCode::BAD_REQUEST, "Invalid JSON.")))
}

fn terminal_label(value: Option<&Value>) -> Result<Option<Value>, Box<axum::response::Response>> {
    let invalid = || {
        Box::new(string_error_raw(
            StatusCode::BAD_REQUEST,
            "Field 'label' must be { room: string (<=500), group: non-empty string (<=80) }.",
        ))
    };
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(object) = value.as_object() else {
        return Err(invalid());
    };
    let Some(group) = object.get("group").and_then(Value::as_str) else {
        return Err(invalid());
    };
    if group.is_empty() || group.encode_utf16().count() > 80 {
        return Err(invalid());
    }
    let room = match object.get("room") {
        None => "",
        Some(Value::String(room)) => room,
        _ => return Err(invalid()),
    };
    if room.encode_utf16().count() > 500 {
        return Err(invalid());
    }
    Ok(Some(json!({"group":group,"room":room})))
}

fn insert_capacity(value: &mut Value, terminal_count: usize, selected_terminal_id: Value) {
    value["selectedTerminalId"] = selected_terminal_id;
    value["maxTerminals"] = json!(MAX_TERMINALS);
    value["terminalCount"] = json!(terminal_count);
    value["availableSlots"] = json!(MAX_TERMINALS.saturating_sub(terminal_count));
    value["canCreate"] = json!(terminal_count < MAX_TERMINALS);
}

fn set_owned(terminal_id: &str, owned: bool) {
    let mut ids = AGENT_OWNED_TERMINAL_IDS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if owned {
        if !ids.iter().any(|id| id == terminal_id) {
            ids.push(terminal_id.to_owned());
        }
    } else {
        ids.retain(|id| id != terminal_id);
    }
}

fn is_owned(terminal_id: &str) -> bool {
    AGENT_OWNED_TERMINAL_IDS
        .lock()
        .map(|ids| ids.iter().any(|id| id == terminal_id))
        .unwrap_or(false)
}

fn valid_mutation_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && matches!(bytes[14], b'1'..=b'5')
        && matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
}
