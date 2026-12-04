use std::sync::LazyLock;

use axum::{http::StatusCode, response::Response};
use coterm_contracts::dto::{AgentApiReviewResult, AgentApiWorkflowOutcome};
use coterm_core::AgentApiError;
use coterm_security::{redact_secrets, safe_error_message};
use fancy_regex::Regex;
use serde_json::{Value, json};

use super::{AgentApiService, json_ok_raw, json_response_raw, string_error_raw};

pub(super) async fn get(service: &AgentApiService, workflow_id: &str) -> Response {
    let Some(repository) = service.workflow_repository() else {
        return string_error_raw(
            StatusCode::SERVICE_UNAVAILABLE,
            "AgentApi orchestrator is unavailable.",
        );
    };
    let workflow_id = workflow_id.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let repository = repository.lock().map_err(|_| ())?;
        let workflow = repository
            .get_agent_api_workflow(&workflow_id)
            .map_err(|_| ())?;
        let Some(workflow) = workflow else {
            return Ok(None);
        };
        let steps = repository
            .list_agent_api_steps(&workflow_id)
            .map_err(|_| ())?;
        Ok(Some((workflow, steps)))
    })
    .await;
    let (mut workflow, steps) = match result {
        Ok(Ok(Some(result))) => result,
        Ok(Ok(None)) => {
            return string_error_raw(StatusCode::NOT_FOUND, "AgentApi workflow not found.");
        }
        Ok(Err(())) | Err(_) => {
            return string_error_raw(StatusCode::INTERNAL_SERVER_ERROR, "Workflow read failed.");
        }
    };

    let workspace_path = workflow.worktree_path.clone();
    let steps = steps
        .into_iter()
        .map(|mut step| {
            step.outcome = step
                .outcome
                .map(|outcome| redact_outcome(outcome, workspace_path.as_deref()));
            step
        })
        .collect::<Vec<_>>();
    json_ok_raw(json!({"workflow": redact_workflow(&mut workflow), "steps": steps}))
}

pub(super) async fn create(service: &AgentApiService, body: &str) -> Response {
    let Some(orchestrator) = service.workflow_orchestrator() else {
        return string_error_raw(
            StatusCode::SERVICE_UNAVAILABLE,
            "AgentApi orchestrator is unavailable.",
        );
    };
    let input = match serde_json::from_str(if body.is_empty() { "{}" } else { body }) {
        Ok(input) => input,
        Err(_) => {
            return string_error_raw(StatusCode::BAD_REQUEST, "Invalid workflow request.");
        }
    };
    match orchestrator.create(input).await {
        Ok(mut workflow) => json_response_raw(
            StatusCode::ACCEPTED,
            json!({"ok":true,"workflow":redact_workflow(&mut workflow)}),
        ),
        Err(AgentApiError::InvalidInput) => {
            string_error_raw(StatusCode::BAD_REQUEST, "Invalid workflow request.")
        }
        Err(AgentApiError::Conflict(message)) => conflict(message),
        Err(AgentApiError::NotFound | AgentApiError::Failed(_)) => string_error_raw(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Workflow creation failed.",
        ),
    }
}

pub(super) async fn mutate(
    service: &AgentApiService,
    workflow_id: &str,
    action: &str,
    body: &str,
) -> Response {
    let Some(orchestrator) = service.workflow_orchestrator() else {
        return string_error_raw(
            StatusCode::SERVICE_UNAVAILABLE,
            "AgentApi orchestrator is unavailable.",
        );
    };
    if !trim_js(body).is_empty() && serde_json::from_str::<Value>(body).is_err() {
        return string_error_raw(StatusCode::BAD_REQUEST, "Invalid JSON.");
    }
    let result = match action {
        "pause" => orchestrator.pause(workflow_id).await,
        "resume" => orchestrator.resume(workflow_id).await,
        "cancel" => orchestrator.cancel(workflow_id).await,
        _ => unreachable!("route only dispatches fixed workflow actions"),
    };
    match result {
        Ok(mut workflow) => json_ok_raw(json!({"workflow":redact_workflow(&mut workflow)})),
        Err(AgentApiError::NotFound) => {
            string_error_raw(StatusCode::NOT_FOUND, "AgentApi workflow not found.")
        }
        Err(AgentApiError::Conflict(message)) => conflict(message),
        Err(AgentApiError::InvalidInput | AgentApiError::Failed(_)) => string_error_raw(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Workflow mutation failed.",
        ),
    }
}

fn conflict(message: String) -> Response {
    json_response_raw(
        StatusCode::CONFLICT,
        json!({"ok":false,"error":safe_error_message(message)}),
    )
}

fn redact_workflow(
    workflow: &mut coterm_contracts::dto::AgentApiWorkflow,
) -> &coterm_contracts::dto::AgentApiWorkflow {
    let workspace_path = workflow.worktree_path.clone();
    workflow.task = redact_text(&workflow.task, workspace_path.as_deref());
    workflow.worktree_path = workspace_path
        .as_ref()
        .filter(|path| !path.is_empty())
        .map(|_| "[PATH REDACTED]".to_owned());
    workflow.last_outcome = workflow
        .last_outcome
        .take()
        .map(|outcome| redact_outcome(outcome, workspace_path.as_deref()));
    workflow
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(|character: char| {
        (character.is_whitespace() && character != '\u{0085}') || character == '\u{feff}'
    })
}

fn redact_outcome(
    mut outcome: AgentApiWorkflowOutcome,
    workspace_path: Option<&str>,
) -> AgentApiWorkflowOutcome {
    outcome.reason = redact_text(&outcome.reason, workspace_path);
    outcome.review = outcome
        .review
        .map(|review| redact_review(review, workspace_path));
    outcome
}

fn redact_review(
    mut review: AgentApiReviewResult,
    workspace_path: Option<&str>,
) -> AgentApiReviewResult {
    review.summary = redact_text(&review.summary, workspace_path);
    review.verification = review
        .verification
        .into_iter()
        .map(|text| redact_text(&text, workspace_path))
        .collect();
    for finding in &mut review.findings {
        finding.file = finding
            .file
            .take()
            .map(|text| redact_text(&text, workspace_path));
        finding.message = redact_text(&finding.message, workspace_path);
        finding.suggested_fix = finding
            .suggested_fix
            .take()
            .map(|text| redact_text(&text, workspace_path));
    }
    review
}

fn redact_text(text: &str, workspace_path: Option<&str>) -> String {
    let workspace_path = workspace_path.unwrap_or("__COTERM_NO_WORKSPACE_PATH__");
    let mut result = redact_secrets(text);
    let workspace = WORKSPACE_SEPARATOR
        .replace_all(workspace_path, "[\\/]")
        .into_owned();
    // Escape only literal path runs, retaining the separator placeholders.
    let mut pattern = String::new();
    for (index, part) in workspace.split("[\\/]").enumerate() {
        if index > 0 {
            pattern.push_str("[\\/]");
        }
        pattern.push_str(&regex::escape(part));
    }
    if let Ok(workspace) = Regex::new(&format!("(?i){pattern}")) {
        result = workspace
            .replace_all(&result, "[PATH REDACTED]")
            .into_owned();
    }
    for (pattern, replacement) in TEXT_PATTERNS.iter() {
        result = pattern.replace_all(&result, *replacement).into_owned();
    }
    for pattern in ID_PATTERNS.iter() {
        result = pattern.replace_all(&result, "[ID REDACTED]").into_owned();
    }
    result
}

static WORKSPACE_SEPARATOR: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\\/]+").unwrap());
static TEXT_PATTERNS: [(LazyLock<Regex>, &str); 5] = [
    (
        LazyLock::new(|| Regex::new(r#"((["'])(?:[A-Za-z]:\\|\\\\)[^"'\r\n<>|?*]+\2)"#).unwrap()),
        "[PATH REDACTED]",
    ),
    (
        LazyLock::new(|| {
            Regex::new(r#"(?:\b[A-Za-z]:\\|\\\\[^\\\r\n]+\\)(?:[^\\\r\n\"'<>|?*]+\\)*[^\\\r\n\"'<>|?*]+?\.[A-Za-z0-9]{1,10}"#).unwrap()
        }),
        "[PATH REDACTED]",
    ),
    (
        LazyLock::new(|| {
            Regex::new(r#"(?:\b[A-Za-z]:\\|\\\\[^\\;\r\n]+\\)[^;\"'<>|?*\r\n]*?(?=[;,)\]\r\n]|$)"#)
                .unwrap()
        }),
        "[PATH REDACTED]",
    ),
    (
        LazyLock::new(|| Regex::new(r#"(?:\b[A-Za-z]:\\|\\\\[^\\\s]+\\)[^\s\"'<>|?*]+"#).unwrap()),
        "[PATH REDACTED]",
    ),
    (
        LazyLock::new(|| {
            Regex::new(r#"(?im)(^|[\s(\"'`])/(?:Users|home|root|mnt|tmp|var|etc)/[^\s\"'`<>]*"#)
                .unwrap()
        }),
        "$1[PATH REDACTED]",
    ),
];
static ID_PATTERNS: [LazyLock<Regex>; 2] = [
    LazyLock::new(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap()
    }),
    LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:session|sess|thread|conversation)[_-][A-Za-z0-9_-]{8,}\b").unwrap()
    }),
];

#[cfg(test)]
mod tests {
    use super::redact_text;

    #[test]
    fn workflow_text_redaction_preserves_original_secret_and_path_rules() {
        let text = "authToken=workflow-secret /tmp/worktree/src/main.rs /home/example/private.txt session_12345678 and 123e4567-e89b-42d3-a456-426614174000";
        let redacted = redact_text(text, Some("/tmp/worktree"));
        assert!(!redacted.contains("workflow-secret"));
        assert!(!redacted.contains("/tmp/worktree"));
        assert!(!redacted.contains("/home/example/private.txt"));
        assert!(!redacted.contains("session_12345678"));
        assert!(!redacted.contains("123e4567-e89b-42d3-a456-426614174000"));
        assert!(redacted.contains("[PATH REDACTED]/src/main.rs"));
        assert!(redacted.contains("[ID REDACTED]"));
        assert_eq!(
            redact_text("/TMP/WORKTREE/src/main.rs", Some("/tmp/worktree")),
            "[PATH REDACTED]/src/main.rs"
        );
    }
}
