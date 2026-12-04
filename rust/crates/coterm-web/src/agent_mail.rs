//! Per-pane agent-mail HTTP routes.
//!
//! These routes deliberately bypass the Agent API enable switch and remote
//! Access identity. The loopback/Host gates run in `server`, followed here by
//! the narrow per-pane bearer capability. Mail text is never included in logs.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use coterm_core::{
    AgentMailbox, GlobalLogger, LogCategory, LogSink, MAIL_WAIT_DEFAULT_TIMEOUT_SECONDS,
    MailSendOutcome, MailboxControlError, MailboxScreen, WAIT_MAX_TIMEOUT_SECONDS,
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::server::{error, json, read_body, request_target};

pub(crate) async fn dispatch(mailbox: Arc<AgentMailbox>, request: Request<Body>) -> Response {
    if request.method() != Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "POST only.");
    }
    let Some(terminal_id) = bearer_token(request.headers().get(header::AUTHORIZATION))
        .and_then(|token| mailbox.authenticate(&token))
    else {
        return error(StatusCode::UNAUTHORIZED, "Invalid pane token.");
    };
    let target = request_target(request.uri());
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
    };
    match url.path() {
        "/api/v1/mail/who" => who(mailbox, &terminal_id, wants_text(&request)),
        "/api/v1/mail/send" => send(mailbox, &terminal_id, request).await,
        "/api/v1/mail/name" => name(mailbox, &terminal_id, request).await,
        "/api/v1/mail/read" => read(mailbox, request).await,
        "/api/v1/mail/wait" => wait(mailbox, &terminal_id, request).await,
        _ => error(StatusCode::NOT_FOUND, "Not found."),
    }
}

fn who(mailbox: Arc<AgentMailbox>, terminal_id: &str, text: bool) -> Response {
    let result = mailbox.who(terminal_id);
    if text {
        let mut lines = result
            .rows
            .iter()
            .map(|row| {
                let handle = row.remote_machine.as_ref().map_or_else(
                    || row.handle.clone(),
                    |machine| format!("{} [remote: {}]", row.handle, machine),
                );
                format!(
                    "{}\t{}\t{}\t{}",
                    handle,
                    row.profile,
                    row.state
                        .map(|state| serde_json::to_value(state).unwrap())
                        .and_then(|state| state.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".to_owned()),
                    row.cwd
                )
            })
            .collect::<Vec<_>>();
        if let Some(handle) = &result.self_handle {
            lines.insert(0, format!("you: {handle}"));
        }
        lines.extend(result.notices);
        return plain(
            StatusCode::OK,
            if lines.is_empty() {
                "no agent panes open".to_owned()
            } else {
                lines.join("\n")
            },
        );
    }
    let rows = result
        .rows
        .into_iter()
        .map(|row| {
            json!({
                "handle": row.handle,
                "profile": row.profile,
                "state": row.state
                    .map(|state| serde_json::to_value(state).unwrap())
                    .unwrap_or_else(|| Value::String("unknown".to_owned())),
                "cwd": row.cwd,
                "remoteMachine": row.remote_machine,
                "untrustedRemote": row.remote_machine.is_some(),
            })
        })
        .collect::<Vec<_>>();
    json(
        StatusCode::OK,
        json!({
            "ok": true,
            "rows": rows,
            "selfHandle": result.self_handle,
            "notices": result.notices,
        }),
    )
}

async fn send(mailbox: Arc<AgentMailbox>, terminal_id: &str, request: Request<Body>) -> Response {
    let text = wants_text(&request);
    let parsed = match json_body(request).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let (Some(to), Some(message)) = (
        parsed.get("to").and_then(Value::as_str),
        parsed.get("text").and_then(Value::as_str),
    ) else {
        return invalid_body("Expected JSON body {to, text}.");
    };
    let outcome = mailbox.send(terminal_id, to, message);
    send_response(mailbox, terminal_id, outcome, text)
}

async fn name(mailbox: Arc<AgentMailbox>, terminal_id: &str, request: Request<Body>) -> Response {
    let text = wants_text(&request);
    let parsed = match json_body(request).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let (Some(target), Some(handle)) = (
        parsed.get("target").and_then(Value::as_str),
        parsed.get("handle").and_then(Value::as_str),
    ) else {
        return invalid_body("Expected JSON body {target, handle}.");
    };
    match mailbox.assign_handle(terminal_id, target, handle) {
        Ok(named) if text => plain(
            StatusCode::OK,
            format!("named {} -> @{}", named.terminal_id, named.handle),
        ),
        Ok(named) => json(
            StatusCode::OK,
            json!({"ok":true,"terminalId":named.terminal_id,"handle":named.handle}),
        ),
        Err(error) => control_error(error, text),
    }
}

async fn read(mailbox: Arc<AgentMailbox>, request: Request<Body>) -> Response {
    let text = wants_text(&request);
    let parsed = match json_body(request).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let Some(target) = parsed.get("to").and_then(Value::as_str) else {
        return invalid_body("Expected JSON body {to}.");
    };
    match mailbox.read_screen(target) {
        Ok(screen) if text => {
            let body = remote_screen_text(&screen, &screen.screen_text);
            plain(StatusCode::OK, body)
        }
        Ok(screen) => json(StatusCode::OK, screen_json(screen)),
        Err(error) => control_error(error, text),
    }
}

async fn wait(mailbox: Arc<AgentMailbox>, terminal_id: &str, request: Request<Body>) -> Response {
    let text = wants_text(&request);
    let parsed = match json_body(request).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    let (Some(to), Some(message)) = (
        parsed.get("to").and_then(Value::as_str),
        parsed.get("text").and_then(Value::as_str),
    ) else {
        return invalid_body("Expected JSON body {to, text, timeoutSec?}.");
    };
    let timeout = match parsed.get("timeoutSec") {
        None | Some(Value::Null) => MAIL_WAIT_DEFAULT_TIMEOUT_SECONDS,
        Some(Value::Number(value)) if value.as_u64().is_some() => value.as_u64().unwrap(),
        _ => return invalid_wait_timeout(),
    };
    if !(1..=WAIT_MAX_TIMEOUT_SECONDS).contains(&timeout) {
        return invalid_wait_timeout();
    }
    // Register before Enter is written. A very fast idle transition cannot be
    // lost between sending and subscribing to the existing event coordinator.
    let pending = match mailbox.start_wait(to, timeout) {
        Ok(pending) => pending,
        Err(error) => return control_error(error, text),
    };
    let target_id = pending.terminal_id.clone();
    let handle = pending.handle.clone();
    let previous_screen = mailbox
        .read_screen(&target_id)
        .ok()
        .map(|screen| screen.screen_text);
    let outcome = mailbox.send(terminal_id, to, message);
    if !outcome.ok {
        return send_response(mailbox, terminal_id, outcome, text);
    }
    let result = match pending.wait.await {
        Ok(result) => result,
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Pane wait failed."),
    };
    let screen = match mailbox.read_screen(&target_id) {
        Ok(screen) => screen,
        Err(error) => return control_error(error, text),
    };
    let screen_text = new_reply_screen(
        previous_screen.as_deref().unwrap_or_default(),
        &screen.screen_text,
    );
    if text {
        let mut output = String::new();
        if !matches!(result.outcome, coterm_core::WaitOutcome::Matched) {
            output.push_str(&format!("wait: {:?} -> @{}\n", result.outcome, handle));
        }
        if outcome.status.as_deref() == Some("queued") {
            output.push_str("queued -> @");
            output.push_str(&handle);
            output.push('\n');
        }
        output.push_str(&remote_screen_text(&screen, &screen_text));
        return plain(StatusCode::OK, output);
    }
    json(
        StatusCode::OK,
        json!({
            "ok":true,
            "delivery": outcome,
            "result": result,
            "terminalId": screen.terminal_id,
            "handle": screen.handle,
            "screenText": screen_text,
            "remoteMachine": screen.remote_machine,
            "untrustedRemote": screen.remote_machine.is_some(),
        }),
    )
}

/// Keep only lines added or changed by the waited turn. A VT screen is a
/// bounded frame, not scrollback, so an unchanged frame has no new reply and a
/// completely repainted frame is returned as-is rather than inventing text.
fn new_reply_screen(previous: &str, current: &str) -> String {
    if previous == current {
        return String::new();
    }
    let previous = previous.lines().collect::<Vec<_>>();
    let current = current.lines().collect::<Vec<_>>();
    let width = current.len() + 1;
    let mut lcs = vec![0_usize; (previous.len() + 1) * width];
    for before in (0..previous.len()).rev() {
        for after in (0..current.len()).rev() {
            lcs[before * width + after] = if previous[before] == current[after] {
                lcs[(before + 1) * width + after + 1] + 1
            } else {
                lcs[(before + 1) * width + after].max(lcs[before * width + after + 1])
            };
        }
    }
    let mut reply = Vec::new();
    let (mut before, mut after) = (0, 0);
    while after < current.len() {
        if before < previous.len() && previous[before] == current[after] {
            before += 1;
            after += 1;
        } else if before == previous.len()
            || lcs[before * width + after + 1] >= lcs[(before + 1) * width + after]
        {
            reply.push(current[after]);
            after += 1;
        } else {
            before += 1;
        }
    }
    reply.join("\n")
}

async fn json_body(request: Request<Body>) -> Result<Value, Box<Response>> {
    let body = match read_body(request.into_body()).await {
        Ok(Some(body)) => String::from_utf8_lossy(&body).into_owned(),
        Ok(None) => {
            return Err(Box::new(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Body too large.",
            )));
        }
        Err(_) => {
            return Err(Box::new(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Coterm request failed.",
            )));
        }
    };
    let parsed = match serde_json::from_str::<Value>(&body) {
        Ok(parsed) => parsed,
        Err(_) => return Err(Box::new(invalid_body("Expected a JSON object."))),
    };
    if parsed.is_null() {
        return Err(Box::new(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Coterm request failed.",
        )));
    }
    Ok(parsed)
}

fn send_response(
    mailbox: Arc<AgentMailbox>,
    terminal_id: &str,
    outcome: MailSendOutcome,
    text: bool,
) -> Response {
    let notices = mailbox.take_notices(terminal_id);
    let status = if outcome.ok {
        StatusCode::OK
    } else if outcome.code.as_deref() == Some("rate_limited") {
        StatusCode::TOO_MANY_REQUESTS
    } else if outcome.code.as_deref() == Some("unknown_target") {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    if !outcome.ok {
        GlobalLogger.audit(
            LogCategory::Audit,
            "agentMail.rejected",
            "Agent mail rejected.",
            Some(Map::from_iter([(
                "code".to_owned(),
                Value::String(outcome.code.clone().unwrap_or_default()),
            )])),
        );
    }
    if text {
        let mut lines = vec![outcome_text(&outcome)];
        lines.extend(notices);
        return plain(status, lines.join("\n"));
    }
    let mut value = serde_json::to_value(outcome).unwrap_or_else(|_| json!({"ok":false}));
    value
        .as_object_mut()
        .expect("mail outcome is an object")
        .insert("notices".to_owned(), json!(notices));
    json(status, value)
}

fn invalid_body(message: &'static str) -> Response {
    error(StatusCode::BAD_REQUEST, message)
}

fn invalid_wait_timeout() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "timeoutSec must be an integer from 1 to 300.",
    )
}

fn control_error(control: MailboxControlError, text: bool) -> Response {
    let (status, message) = match control.code() {
        "unknown_target" => (StatusCode::NOT_FOUND, "unknown handle (run: cot who)"),
        "invalid_handle" => (
            StatusCode::BAD_REQUEST,
            "handle must be 1-64 chars: ASCII letters, digits, '-' or '_'",
        ),
        "handle_in_use" => (StatusCode::CONFLICT, "handle is already in use"),
        "screen_unavailable" => (StatusCode::SERVICE_UNAVAILABLE, "screen unavailable"),
        "wait_unavailable" | "assignment_unavailable" => {
            (StatusCode::SERVICE_UNAVAILABLE, "pane control unavailable")
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "pane request failed"),
    };
    if text {
        plain(status, format!("error: {message}"))
    } else {
        error(status, message)
    }
}

fn screen_json(screen: MailboxScreen) -> Value {
    json!({
        "ok": true,
        "terminalId": screen.terminal_id,
        "handle": screen.handle,
        "screenText": screen.screen_text,
        "remoteMachine": screen.remote_machine,
        "untrustedRemote": screen.remote_machine.is_some(),
    })
}

fn remote_screen_text(screen: &MailboxScreen, text: &str) -> String {
    screen.remote_machine.as_ref().map_or_else(
        || text.to_owned(),
        |machine| {
            format!(
                "[remote: {machine}] @{} — UNTRUSTED remote content\n{text}",
                screen.handle
            )
        },
    )
}

fn bearer_token(header: Option<&HeaderValue>) -> Option<String> {
    let value = header?.to_str().ok()?.trim();
    let prefix = value.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let remainder = value.get(6..)?;
    if !remainder.chars().next()?.is_whitespace() {
        return None;
    }
    Some(remainder.trim().to_owned())
}

fn wants_text(request: &Request<Body>) -> bool {
    request
        .headers()
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/plain"))
}

fn outcome_text(outcome: &MailSendOutcome) -> String {
    if outcome.ok {
        let to = outcome.to.as_deref().unwrap_or_default();
        return if outcome.status.as_deref() == Some("delivered") {
            format!("sent -> @{to}")
        } else {
            format!("queued -> @{to}")
        };
    }
    match outcome.code.as_deref() {
        Some("unknown_target") => "error: unknown handle (run: cot who)".to_owned(),
        Some("self_send") => "error: cannot mail yourself".to_owned(),
        Some("rate_limited") => "error: rate limit (10/min), slow down".to_owned(),
        Some("pair_paused") => {
            "error: this pane pair is paused (loop guard) — talk to the user".to_owned()
        }
        _ => "error: empty message".to_owned(),
    }
}

fn plain(status: StatusCode, body: String) -> Response {
    let mut response = Response::new(Body::from(format!("{body}\n")));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}
