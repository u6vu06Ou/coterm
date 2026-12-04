//! Token-gated remote pairing routes.
//!
//! The desktop supplies an adapter to its existing command router. Keeping the
//! transport here and the operations behind `AgentRemoteOperations` means HTTP
//! and Tauri execute exactly the same host and machine handlers.

use async_trait::async_trait;
use axum::{
    http::{Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value, json};

use super::{AgentApiService, json_ok, string_error, typed_error};

const DEFAULT_REVERSE_PORT: u16 = 18_421;
const DEFAULT_MACHINE_PORT: u16 = 18_420;
const PAIRING_ALPHABET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

type InputResult<T> = Result<T, &'static str>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentRemoteOperation {
    HostStatus,
    HostStart,
    HostStop,
    HostPair,
    MachinesList,
    MachineAdd,
    MachineRemove,
}

impl AgentRemoteOperation {
    /// The registered desktop command reused by this HTTP transport.
    pub const fn command_name(self) -> &'static str {
        match self {
            Self::HostStatus => "remote:host:status",
            Self::HostStart => "remote:host:start",
            Self::HostStop => "remote:host:stop",
            Self::HostPair => "remote:host:pair",
            Self::MachinesList => "remote:machines:list",
            Self::MachineAdd => "remote:machine:add",
            Self::MachineRemove => "remote:machine:remove",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentRemoteError {
    pub code: String,
    pub message: String,
}

#[async_trait]
pub trait AgentRemoteOperations: Send + Sync + 'static {
    async fn invoke(
        &self,
        operation: AgentRemoteOperation,
        input: Value,
    ) -> Result<Value, AgentRemoteError>;
}

pub(super) async fn dispatch(
    service: &AgentApiService,
    method: &Method,
    segments: &[&str],
    body: &str,
) -> Response {
    match (method, segments) {
        (&Method::GET, ["remote", "host"]) => {
            invoke(service, AgentRemoteOperation::HostStatus, json!({}), "host").await
        }
        (&Method::POST, ["remote", "host", "start"]) => {
            let input = match start_input(body) {
                Ok(input) => input,
                Err(message) => return bad_input(message),
            };
            invoke(service, AgentRemoteOperation::HostStart, input, "host").await
        }
        (&Method::POST, ["remote", "host", "stop"]) => {
            if let Err(message) = empty_object_body(body) {
                return bad_input(message);
            }
            invoke(service, AgentRemoteOperation::HostStop, json!({}), "host").await
        }
        (&Method::POST, ["remote", "host", "pair"]) => {
            if let Err(message) = empty_object_body(body) {
                return bad_input(message);
            }
            invoke(
                service,
                AgentRemoteOperation::HostPair,
                json!({}),
                "pairing",
            )
            .await
        }
        (&Method::GET, ["remote", "machines"]) => {
            invoke(
                service,
                AgentRemoteOperation::MachinesList,
                json!({}),
                "machines",
            )
            .await
        }
        (&Method::POST, ["remote", "machines"]) => {
            let input = match add_input(body) {
                Ok(input) => input,
                Err(message) => return bad_input(message),
            };
            invoke(service, AgentRemoteOperation::MachineAdd, input, "machine").await
        }
        (&Method::DELETE, ["remote", "machines"]) => bad_input("A machine id is required."),
        (&Method::DELETE, ["remote", "machines", machine_id]) => {
            let machine_id = percent_encoding::percent_decode_str(machine_id)
                .decode_utf8()
                .ok()
                .filter(|id| {
                    !id.is_empty()
                        && id.trim() == id
                        && !id.contains('/')
                        && !id.chars().any(char::is_control)
                })
                .map(|id| id.into_owned());
            let Some(machine_id) = machine_id else {
                return bad_input("A valid machine id is required.");
            };
            match invoke(
                service,
                AgentRemoteOperation::MachineRemove,
                json!({"machineId": machine_id}),
                "removed",
            )
            .await
            {
                response if response.status() == StatusCode::OK => json_ok(json!({
                    "machineId": machine_id,
                })),
                response => response,
            }
        }
        _ => string_error(StatusCode::NOT_FOUND, "Not found."),
    }
}

async fn invoke(
    service: &AgentApiService,
    operation: AgentRemoteOperation,
    input: Value,
    payload_key: &str,
) -> Response {
    let Some(remote) = service.remote_operations() else {
        return string_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Remote operations are unavailable.",
        );
    };
    match remote.invoke(operation, input).await {
        Ok(_value) if payload_key == "removed" => json_ok(json!({})),
        Ok(value) => json_ok(json!({payload_key: value})),
        Err(error) => {
            let status = match error.code.as_str() {
                "INVALID_COMMAND_ARGUMENTS"
                | "REMOTE_INVALID_INPUT"
                | "REMOTE_REQUEST_REJECTED" => StatusCode::BAD_REQUEST,
                "REMOTE_PAIRING_REVOKED" => StatusCode::CONFLICT,
                "COMMAND_UNAVAILABLE" | "REMOTE_UNAVAILABLE" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            typed_error(status, &error.code, &error.message)
        }
    }
}

fn start_input(body: &str) -> InputResult<Value> {
    let mut object = object_body(body, false)?.ok_or("Expected a JSON object.")?;
    reject_unknown(&object, &["sshHost", "reversePort"])?;
    let ssh_host = required_string(&mut object, "sshHost")?;
    if !valid_ssh_host(&ssh_host) {
        return Err(
            "sshHost must be non-empty and contain no leading dash, whitespace, or control characters.",
        );
    }
    let reverse_port = optional_port(&mut object, "reversePort")?.unwrap_or(DEFAULT_REVERSE_PORT);
    validate_reverse_port(reverse_port)?;
    Ok(json!({
        "input": {
            "sshAlias": ssh_host,
            "reversePort": reverse_port,
        }
    }))
}

fn add_input(body: &str) -> InputResult<Value> {
    let mut object = object_body(body, false)?.ok_or("Expected a JSON object.")?;
    reject_unknown(&object, &["name", "sshHost", "port", "pairingCode"])?;
    let name = required_string(&mut object, "name")?;
    if name.is_empty() || name.chars().any(char::is_control) {
        return Err("name must be non-empty printable text.");
    }
    let ssh_host = required_string(&mut object, "sshHost")?;
    if !valid_ssh_host(&ssh_host) {
        return Err(
            "sshHost must be non-empty and contain no leading dash, whitespace, or control characters.",
        );
    }
    let port = optional_port(&mut object, "port")?.unwrap_or(DEFAULT_MACHINE_PORT);
    validate_machine_port(port)?;
    let raw_code = required_string(&mut object, "pairingCode")?;
    let pairing_code = raw_code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_uppercase)
        .collect::<String>();
    if pairing_code.len() != 8 || !pairing_code.chars().all(|c| PAIRING_ALPHABET.contains(c)) {
        return Err("pairingCode must be an 8-character Coterm pairing code.");
    }
    Ok(json!({
        "input": {
            "name": name,
            "sshAlias": ssh_host,
            "remotePort": port,
            "code": pairing_code,
        }
    }))
}

fn object_body(body: &str, empty_allowed: bool) -> InputResult<Option<Map<String, Value>>> {
    if body.trim().is_empty() && empty_allowed {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(object)) => Ok(Some(object)),
        _ => Err("Expected a JSON object."),
    }
}

fn empty_object_body(body: &str) -> InputResult<()> {
    match object_body(body, true)? {
        None => Ok(()),
        Some(object) if object.is_empty() => Ok(()),
        Some(_) => Err("Expected an empty JSON object."),
    }
}

fn reject_unknown(object: &Map<String, Value>, allowed: &[&str]) -> InputResult<()> {
    if object.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err("The request contains an unknown field.")
    }
}

fn required_string(object: &mut Map<String, Value>, key: &str) -> InputResult<String> {
    optional_string(object, key)?.ok_or("A required string field is missing.")
}

fn optional_string(object: &mut Map<String, Value>, key: &str) -> InputResult<Option<String>> {
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_owned())),
        Some(_) => Err("A string field has the wrong type."),
    }
}

fn optional_port(object: &mut Map<String, Value>, key: &str) -> InputResult<Option<u16>> {
    match object.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(value)) => value
            .as_u64()
            .and_then(|value| u16::try_from(value).ok())
            .map(Some)
            .ok_or("Port must be an integer from 18000 to 18999."),
        Some(_) => Err("Port must be an integer from 18000 to 18999."),
    }
}

fn validate_machine_port(port: u16) -> InputResult<()> {
    if !(18_000..=18_999).contains(&port) || reserved_port(port) {
        return Err("port must be an integer from 18000 to 18999.");
    }
    Ok(())
}

fn validate_reverse_port(port: u16) -> InputResult<()> {
    if port == 18_420 {
        return Err("reversePort 18420 is reserved.");
    }
    if !(18_000..=18_999).contains(&port) || reserved_port(port) {
        return Err("reversePort must be an unreserved integer from 18000 to 18999.");
    }
    Ok(())
}

fn reserved_port(port: u16) -> bool {
    [4_001, 4_003, 7_681, 8_799, 8_800].contains(&port)
}

fn valid_ssh_host(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !value.starts_with('-')
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn bad_input(message: &'static str) -> Response {
    typed_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", message)
}
