//! Typed NDJSON protocol for the optional Playwright sidecar.
//!
//! This module contains no executable discovery. `sidecar_process` owns the
//! optional child; upper layers supply its trusted resources and host callback
//! services. Stdout is protocol data only, never a log stream or an arbitrary
//! JavaScript bridge.

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    sync::CancellationToken,
};
use uuid::Uuid;

use crate::{
    BROWSER_ARTIFACT_CALLBACK_LIMIT, BrowserActionDefinition, BrowserActionErrorCode,
    BrowserApprovalRequest, BrowserArtifactAddRequest, BrowserArtifactHost,
    BrowserArtifactRelatedRequest, BrowserArtifactSaveRequest, BrowserArtifactSaved,
    BrowserArtifactSearchRequest, BrowserPreviewRequest, BrowserRuntimeTransport,
    BrowserScreenshotSaveRequest, BrowserServiceError, BrowserSidecarHost,
    host::RejectingBrowserSidecarHost,
};

pub const SIDECAR_PROTOCOL_VERSION: u8 = 2;
pub const SIDECAR_LINE_LIMIT: usize = 1_000_000;
const SIDECAR_ERROR_MESSAGE_LIMIT: usize = 8_192;

#[derive(Serialize)]
struct ExecuteRequest<'a> {
    protocol: u8,
    op: &'static str,
    id: Uuid,
    action: &'a str,
    input: &'a Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SidecarResponse {
    id: Uuid,
    ok: bool,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<SidecarError>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostCallbackRequest {
    protocol: u8,
    op: String,
    id: Uuid,
    #[serde(rename = "callId")]
    call_id: Uuid,
    kind: HostCallbackKind,
    input: Value,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
enum HostCallbackKind {
    Approval,
    SecretResolve,
    SecretConsume,
    SessionClosed,
    SessionAutoGrant,
    ArtifactSave,
    ArtifactAddDocument,
    ArtifactScreenshot,
    ArtifactSearch,
    ArtifactRelated,
    ArtifactSaved,
    PreviewLocalFile,
    RuntimePolicy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SecretRequest {
    secret_ref: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionClosedRequest {
    session_id: String,
}

#[derive(Serialize)]
struct HostCallbackResponse {
    protocol: u8,
    op: &'static str,
    id: Uuid,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<SidecarError>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SidecarError {
    code: BrowserActionErrorCode,
    message: String,
    #[serde(
        default,
        rename = "retryAfterMs",
        skip_serializing_if = "Option::is_none"
    )]
    retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suggestion: Option<Vec<String>>,
}

struct SidecarCall {
    id: Uuid,
    action: String,
    input: Value,
    reply: oneshot::Sender<Result<Value, BrowserServiceError>>,
}

/// A sequential request/response connection with an owned reader actor. The
/// registry's timeout may drop the caller future, but the actor still drains
/// that request's response before sending another one. Host callbacks may be
/// interleaved only with their owning execute ID; a late response therefore
/// cannot complete or approve a later action.
pub struct BrowserSidecarClient {
    calls: mpsc::Sender<SidecarCall>,
    shutdown: CancellationToken,
}

impl BrowserSidecarClient {
    pub fn new<W, R>(writer: W, reader: R) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        Self::new_with_host(writer, reader, Arc::new(RejectingBrowserSidecarHost))
    }

    pub fn new_with_artifact_host<W, R>(
        writer: W,
        reader: R,
        artifacts: Arc<dyn BrowserArtifactHost>,
    ) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        Self::new_with_artifacts(
            writer,
            reader,
            Arc::new(RejectingBrowserSidecarHost),
            Some(artifacts),
        )
    }

    pub fn new_with_host<W, R>(writer: W, reader: R, host: Arc<dyn BrowserSidecarHost>) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        Self::new_with_artifacts(writer, reader, host, None)
    }

    pub fn new_with_artifacts<W, R>(
        writer: W,
        reader: R,
        host: Arc<dyn BrowserSidecarHost>,
        artifacts: Option<Arc<dyn BrowserArtifactHost>>,
    ) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (calls, receiver) = mpsc::channel(32);
        let shutdown = CancellationToken::new();
        tokio::spawn(sidecar_actor(
            writer,
            reader,
            receiver,
            host,
            artifacts,
            shutdown.clone(),
        ));
        Self { calls, shutdown }
    }

    /// Close protocol I/O and release any exchange still waiting for a reply.
    pub fn close(&self) {
        self.shutdown.cancel();
    }
}

impl Drop for BrowserSidecarClient {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[async_trait]
impl BrowserRuntimeTransport for BrowserSidecarClient {
    async fn execute(
        &self,
        action: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        let id = Uuid::new_v4();
        let (reply, response) = oneshot::channel();
        self.calls
            .send(SidecarCall {
                id,
                action: action.id.clone(),
                input,
                reply,
            })
            .await
            .map_err(|_| sidecar_unavailable())?;
        response.await.map_err(|_| sidecar_unavailable())?
    }
}

async fn sidecar_actor<W, R>(
    writer: W,
    reader: R,
    mut calls: mpsc::Receiver<SidecarCall>,
    host: Arc<dyn BrowserSidecarHost>,
    artifacts: Option<Arc<dyn BrowserArtifactHost>>,
    shutdown: CancellationToken,
) where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut writer = writer;
    let mut reader = FramedRead::new(
        reader,
        LinesCodec::new_with_max_length(BROWSER_ARTIFACT_CALLBACK_LIMIT),
    );
    loop {
        let call = tokio::select! {
            () = shutdown.cancelled() => break,
            call = calls.recv() => call,
        };
        let Some(call) = call else {
            break;
        };
        let request = ExecuteRequest {
            protocol: SIDECAR_PROTOCOL_VERSION,
            op: "execute",
            id: call.id,
            action: &call.action,
            input: &call.input,
        };
        let result = tokio::select! {
            () = shutdown.cancelled() => break,
            result = exchange(&mut writer, &mut reader, &request, &host, &artifacts) => result,
        };
        match result {
            Ok(response) if response.id == call.id => {
                let outcome = match response {
                    SidecarResponse {
                        ok: true,
                        result,
                        error: None,
                        ..
                    } => Ok(result.unwrap_or(Value::Null)),
                    SidecarResponse {
                        ok: false,
                        result: None,
                        error: Some(error),
                        ..
                    } => Err(sidecar_error(error)),
                    _ => {
                        let _ = call.reply.send(Err(protocol_error(
                            "Browser sidecar returned an ambiguous result.",
                        )));
                        break;
                    }
                };
                let _ = call.reply.send(outcome);
            }
            Ok(_) => {
                // A wrong ID is a protocol failure. Do not continue a stream
                // whose correlation can no longer be trusted.
                let _ = call.reply.send(Err(protocol_error(
                    "Browser sidecar returned the wrong request ID.",
                )));
                break;
            }
            Err(error) => {
                let fatal = error.code == BrowserActionErrorCode::InternalError
                    || error.code == BrowserActionErrorCode::BrowserCrashed;
                let _ = call.reply.send(Err(error.clone()));
                if fatal {
                    break;
                }
            }
        }
    }
}

async fn exchange<W, R>(
    writer: &mut W,
    reader: &mut FramedRead<R, LinesCodec>,
    request: &ExecuteRequest<'_>,
    host: &Arc<dyn BrowserSidecarHost>,
    artifacts: &Option<Arc<dyn BrowserArtifactHost>>,
) -> Result<SidecarResponse, BrowserServiceError>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    write_message(writer, request).await?;
    loop {
        let Some(line) = reader.next().await else {
            return Err(sidecar_unavailable());
        };
        let line = line.map_err(|_| {
            protocol_error("Browser sidecar emitted an invalid or oversized NDJSON line.")
        })?;
        let message: Value = serde_json::from_str(&line)
            .map_err(|_| protocol_error("Browser sidecar response was not valid JSON."))?;
        if line.len() > SIDECAR_LINE_LIMIT && !is_large_artifact_callback(&message) {
            return Err(protocol_error(
                "Browser sidecar emitted an oversized non-artifact NDJSON line.",
            ));
        }
        if message.get("op").is_none() {
            return serde_json::from_value(message).map_err(|_| {
                protocol_error("Browser sidecar response did not match the protocol.")
            });
        }

        let callback: HostCallbackRequest = serde_json::from_value(message)
            .map_err(|_| protocol_error("Browser sidecar callback did not match the protocol."))?;
        if callback.protocol != SIDECAR_PROTOCOL_VERSION
            || callback.op != "host.callback"
            || callback.call_id != request.id
        {
            return Err(protocol_error(
                "Browser sidecar callback was not bound to the active request.",
            ));
        }
        let response = answer_callback(
            callback.id,
            callback.kind,
            callback.input,
            request,
            host,
            artifacts,
        )
        .await;
        write_message(writer, &response).await?;
    }
}

async fn answer_callback(
    id: Uuid,
    kind: HostCallbackKind,
    input: Value,
    execute: &ExecuteRequest<'_>,
    host: &Arc<dyn BrowserSidecarHost>,
    artifacts: &Option<Arc<dyn BrowserArtifactHost>>,
) -> HostCallbackResponse {
    let outcome = match kind {
        HostCallbackKind::RuntimePolicy if input == serde_json::json!({}) => {
            host.runtime_policy().await.and_then(callback_value)
        }
        HostCallbackKind::RuntimePolicy => Err(invalid_callback_input()),
        HostCallbackKind::Approval => {
            match serde_json::from_value::<BrowserApprovalRequest>(input) {
                Ok(request) if approval_matches(execute, &request) => {
                    host.request_approval(request).await.and_then(|outcome| {
                        serde_json::to_value(outcome).map_err(|_| internal_callback_error())
                    })
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::SecretResolve | HostCallbackKind::SecretConsume => {
            let consume = matches!(kind, HostCallbackKind::SecretConsume);
            match serde_json::from_value::<SecretRequest>(input) {
                Ok(request)
                    if valid_secret_reference(&request.secret_ref)
                        && secret_reference_matches(execute, &request.secret_ref, consume) =>
                {
                    if consume {
                        host.consume_secret(&request.secret_ref)
                            .await
                            .map(Value::String)
                    } else {
                        host.resolve_secret(&request.secret_ref)
                            .await
                            .map(Value::String)
                    }
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::SessionClosed => {
            match serde_json::from_value::<SessionClosedRequest>(input) {
                Ok(request) if session_close_matches(execute, &request.session_id) => host
                    .session_closed(&request.session_id)
                    .await
                    .map(|()| Value::Null),
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::SessionAutoGrant => {
            match serde_json::from_value::<SessionClosedRequest>(input) {
                Ok(request)
                    if execute.action == "session.create"
                        && Uuid::parse_str(&request.session_id).is_ok() =>
                {
                    host.grant_new_session(&request.session_id)
                        .await
                        .map(|()| Value::Null)
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactSave => {
            match serde_json::from_value::<BrowserArtifactSaveRequest>(input) {
                Ok(request) if artifact_save_matches(execute) => artifact_service(artifacts)
                    .save_artifact(request)
                    .await
                    .map(Value::String),
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactAddDocument => {
            match serde_json::from_value::<BrowserArtifactAddRequest>(input) {
                Ok(request) if execute.action == "page.crawlSite" => artifact_service(artifacts)
                    .add_document(request)
                    .await
                    .map(|()| Value::Null),
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactScreenshot => {
            match serde_json::from_value::<BrowserScreenshotSaveRequest>(input) {
                Ok(request) if artifact_screenshot_matches(execute) => artifact_service(artifacts)
                    .save_screenshot(request)
                    .await
                    .map(Value::String),
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactSearch => {
            match serde_json::from_value::<BrowserArtifactSearchRequest>(input) {
                Ok(request) if execute.action == "artifact.searchIndex" => {
                    artifact_service(artifacts)
                        .search_artifacts(request)
                        .await
                        .and_then(callback_value)
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactRelated => {
            match serde_json::from_value::<BrowserArtifactRelatedRequest>(input) {
                Ok(request) if execute.action == "artifact.related" => artifact_service(artifacts)
                    .related_artifacts(request)
                    .await
                    .and_then(callback_value),
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::PreviewLocalFile => {
            match serde_json::from_value::<BrowserPreviewRequest>(input) {
                Ok(request)
                    if execute.action == "page.previewLocalFile"
                        && execute.input["path"].as_str() == Some(request.path.as_str()) =>
                {
                    artifact_service(artifacts)
                        .preview_local_file(request)
                        .await
                        .and_then(callback_value)
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
        HostCallbackKind::ArtifactSaved => {
            match serde_json::from_value::<BrowserArtifactSaved>(input) {
                Ok(request) if artifact_saved_matches(execute, &request) => {
                    artifact_service(artifacts)
                        .artifact_saved(request)
                        .await
                        .map(|()| Value::Null)
                }
                Ok(_) | Err(_) => Err(invalid_callback_input()),
            }
        }
    };
    match outcome {
        Ok(result) => HostCallbackResponse {
            protocol: SIDECAR_PROTOCOL_VERSION,
            op: "host.callback.result",
            id,
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => HostCallbackResponse {
            protocol: SIDECAR_PROTOCOL_VERSION,
            op: "host.callback.result",
            id,
            ok: false,
            result: None,
            error: Some(safe_callback_error(error)),
        },
    }
}

fn callback_value(value: impl Serialize) -> Result<Value, BrowserServiceError> {
    serde_json::to_value(value).map_err(|_| internal_callback_error())
}

fn artifact_service(
    artifacts: &Option<Arc<dyn BrowserArtifactHost>>,
) -> Arc<dyn BrowserArtifactHost> {
    artifacts
        .clone()
        .unwrap_or_else(|| Arc::new(UnavailableArtifactHost))
}

fn artifact_save_matches(execute: &ExecuteRequest<'_>) -> bool {
    matches!(execute.action, "page.extract" | "page.saveExtraction")
}

fn artifact_screenshot_matches(execute: &ExecuteRequest<'_>) -> bool {
    matches!(execute.action, "page.screenshot" | "page.elementScreenshot")
}

fn artifact_saved_matches(execute: &ExecuteRequest<'_>, artifact: &BrowserArtifactSaved) -> bool {
    execute.action == "page.screenshot"
        && execute.input["artifactOnly"].as_bool() != Some(true)
        && (1..=4_096).contains(&artifact.path.chars().count())
        && artifact.page_url.chars().count() <= 4_096
        && artifact.title.chars().count() <= 300
        && chrono::DateTime::parse_from_rfc3339(&artifact.saved_at).is_ok()
}

fn unavailable_artifacts() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::NotEnabled,
        "Browser artifact services are unavailable.",
    )
}

struct UnavailableArtifactHost;

#[async_trait]
impl BrowserArtifactHost for UnavailableArtifactHost {
    async fn save_artifact(
        &self,
        _: BrowserArtifactSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn add_document(&self, _: BrowserArtifactAddRequest) -> Result<(), BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn save_screenshot(
        &self,
        _: BrowserScreenshotSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn search_artifacts(
        &self,
        _: BrowserArtifactSearchRequest,
    ) -> Result<Vec<crate::BrowserSearchResult>, BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn related_artifacts(
        &self,
        _: BrowserArtifactRelatedRequest,
    ) -> Result<Vec<crate::BrowserRelatedPage>, BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn preview_local_file(
        &self,
        _: BrowserPreviewRequest,
    ) -> Result<crate::BrowserPreviewResult, BrowserServiceError> {
        Err(unavailable_artifacts())
    }

    async fn artifact_saved(&self, _: BrowserArtifactSaved) -> Result<(), BrowserServiceError> {
        Err(unavailable_artifacts())
    }
}

fn approval_matches(execute: &ExecuteRequest<'_>, approval: &BrowserApprovalRequest) -> bool {
    let expected_action = if execute.action == "page.batchFill" {
        "fill"
    } else {
        execute
            .action
            .strip_prefix("page.")
            .unwrap_or(execute.action)
    };
    approval.action == expected_action
        && execute.input["pageId"]
            .as_str()
            .is_none_or(|page_id| page_id == approval.page_id)
}

fn secret_reference_matches(execute: &ExecuteRequest<'_>, secret_ref: &str, consume: bool) -> bool {
    if consume {
        execute.action == "page.batchFill"
            && execute.input["fields"].as_array().is_some_and(|fields| {
                fields
                    .iter()
                    .any(|field| field["secretRef"].as_str() == Some(secret_ref))
            })
    } else {
        execute.action == "page.fill" && execute.input["secretRef"].as_str() == Some(secret_ref)
    }
}

fn session_close_matches(_execute: &ExecuteRequest<'_>, session_id: &str) -> bool {
    // Idle reclamation can close a session during an unrelated read. Revocation
    // is fail-safe and never grants capability, so it is valid for every action.
    !session_id.is_empty() && session_id.chars().count() <= 128
}

fn internal_callback_error() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::InternalError,
        "Browser host callback failed.",
    )
}

fn valid_secret_reference(reference: &str) -> bool {
    reference
        .strip_prefix("secret://")
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn invalid_callback_input() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::InvalidInput,
        "Browser host callback input is invalid.",
    )
}

fn safe_callback_error(error: BrowserServiceError) -> SidecarError {
    let message = match error.code {
        BrowserActionErrorCode::InvalidInput => "Browser host callback input is invalid.",
        BrowserActionErrorCode::ApprovalDenied => "Browser action approval was denied.",
        BrowserActionErrorCode::ApprovalTimeout => "Browser action approval timed out.",
        BrowserActionErrorCode::SecretUnavailable => "Browser secret is unavailable.",
        _ => "Browser host callback failed.",
    };
    SidecarError {
        code: error.code,
        message: message.to_owned(),
        retry_after_ms: None,
        host: None,
        suggestion: None,
    }
}

fn is_large_artifact_callback(message: &Value) -> bool {
    message.get("op").and_then(Value::as_str) == Some("host.callback")
        && matches!(
            message.get("kind").and_then(Value::as_str),
            Some("artifactSave" | "artifactAddDocument" | "artifactScreenshot")
        )
}

async fn write_message<W>(
    writer: &mut W,
    request: &impl Serialize,
) -> Result<(), BrowserServiceError>
where
    W: AsyncWrite + Unpin,
{
    let mut bytes = serde_json::to_vec(request)
        .map_err(|_| protocol_error("Browser sidecar request could not be serialized."))?;
    if bytes.len() > SIDECAR_LINE_LIMIT {
        return Err(protocol_error(
            "Browser sidecar request exceeds the protocol limit.",
        ));
    }
    bytes.push(b'\n');
    if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
        return Err(sidecar_unavailable());
    }
    Ok(())
}

fn sidecar_error(error: SidecarError) -> BrowserServiceError {
    let message = if error.message.chars().count() > SIDECAR_ERROR_MESSAGE_LIMIT {
        "Browser sidecar returned an oversized error.".to_owned()
    } else if error.message.is_empty() {
        "Browser sidecar action failed.".to_owned()
    } else {
        error.message
    };
    let mut normalized = BrowserServiceError::new(error.code, message);
    normalized.retry_after_ms = error.retry_after_ms;
    normalized.host = error.host;
    normalized.suggestion = error.suggestion;
    normalized.sanitized_metadata()
}

fn sidecar_unavailable() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::BrowserCrashed,
        "Browser sidecar connection is unavailable.",
    )
}

fn protocol_error(message: &'static str) -> BrowserServiceError {
    BrowserServiceError::new(BrowserActionErrorCode::InternalError, message)
}

#[cfg(test)]
mod tests {
    use super::{SidecarError, sidecar_error};
    use crate::{BROWSER_CAPTCHA_SUGGESTIONS, BrowserActionErrorCode};

    #[test]
    fn sidecar_error_preserves_only_bounded_typed_metadata() {
        let busy: SidecarError = serde_json::from_value(serde_json::json!({
            "code":"busy","message":"Busy.","retryAfterMs":1_500
        }))
        .unwrap();
        assert_eq!(sidecar_error(busy).retry_after_ms, Some(1_500));
        let wall: SidecarError = serde_json::from_value(serde_json::json!({
            "code":"captcha_wall","message":"Wall.","host":"example.com:443",
            "suggestion":[BROWSER_CAPTCHA_SUGGESTIONS[0],"https://attacker.invalid/steal"]
        }))
        .unwrap();
        let wall = sidecar_error(wall);
        assert_eq!(wall.code, BrowserActionErrorCode::CaptchaWall);
        assert_eq!(wall.host.as_deref(), Some("example.com:443"));
        assert_eq!(
            wall.suggestion,
            Some(vec![BROWSER_CAPTCHA_SUGGESTIONS[0].to_owned()])
        );

        let injection: SidecarError = serde_json::from_value(serde_json::json!({
            "code":"captcha_wall","message":"Wall.","host":"example.com\r\nx-injected: yes"
        }))
        .unwrap();
        let injection = sidecar_error(injection);
        assert_eq!(injection.host, None);
        assert_eq!(injection.suggestion, None);
    }
}
