use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
};

use coterm_core::{
    ApprovalBroker, ApprovalContext, BrowserInteractionContext, BrowserInteractionKind,
    ProviderApprovalDecision,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{BrowserActionErrorCode, BrowserServiceError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalMode {
    Ask,
    Auto,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserApprovalRequest {
    pub action: String,
    pub level: u8,
    pub session_id: String,
    pub page_id: String,
    pub origin: String,
    pub locator_strategy: Option<String>,
    /// Bounded script text only; resolved secret values never belong here.
    pub preview_script: Option<String>,
    #[serde(default)]
    pub preview_truncated: bool,
}

impl BrowserApprovalRequest {
    pub fn new(
        action: impl Into<String>,
        level: u8,
        session_id: impl Into<String>,
        page_id: impl Into<String>,
        origin: impl Into<String>,
    ) -> Self {
        Self {
            action: action.into(),
            level,
            session_id: session_id.into(),
            page_id: page_id.into(),
            origin: origin.into(),
            locator_strategy: None,
            preview_script: None,
            preview_truncated: false,
        }
    }
}

type PromptFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
type Prompt = Arc<dyn Fn(BrowserApprovalRequest) -> PromptFuture + Send + Sync>;
type ModeProvider = Arc<dyn Fn() -> ApprovalMode + Send + Sync>;
type AutoApproveHook = Arc<dyn Fn(BrowserApprovalRequest) + Send + Sync>;
type GrantHook = Arc<dyn Fn(String, BrowserApprovalRequest) + Send + Sync>;

/// Shared browser consent boundary for desktop, HTTP, MCP, and the sidecar.
/// Grants are deliberately memory-only and scoped to one browser session.
#[derive(Clone, Default)]
pub struct BrowserApprovalService {
    broker: Option<ApprovalBroker>,
    prompt: Option<Prompt>,
    timeout_ms: Option<u64>,
    approval_mode: Option<ModeProvider>,
    on_auto_approve: Option<AutoApproveHook>,
    on_grant: Option<GrantHook>,
    granted_sessions: Arc<Mutex<Vec<String>>>,
}

impl BrowserApprovalService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_broker(mut self, broker: ApprovalBroker) -> Self {
        self.broker = Some(broker);
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_approval_mode_provider(
        mut self,
        provider: impl Fn() -> ApprovalMode + Send + Sync + 'static,
    ) -> Self {
        self.approval_mode = Some(Arc::new(provider));
        self
    }

    pub fn with_prompt<F, Fut>(mut self, prompt: F) -> Self
    where
        F: Fn(BrowserApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.prompt = Some(Arc::new(move |request| Box::pin(prompt(request))));
        self
    }

    pub fn with_auto_approve_hook(
        mut self,
        hook: impl Fn(BrowserApprovalRequest) + Send + Sync + 'static,
    ) -> Self {
        self.on_auto_approve = Some(Arc::new(hook));
        self
    }

    pub fn with_grant_hook(
        mut self,
        hook: impl Fn(String, BrowserApprovalRequest) + Send + Sync + 'static,
    ) -> Self {
        self.on_grant = Some(Arc::new(hook));
        self
    }

    pub async fn request(
        &self,
        request: BrowserApprovalRequest,
    ) -> Result<bool, BrowserServiceError> {
        if request.level < 2 {
            return Ok(true);
        }
        // An explicit per-session grant outranks settings, including level 3.
        if self.is_session_granted(&request.session_id) {
            if let Some(hook) = &self.on_auto_approve {
                hook(request.clone());
            }
            return Ok(true);
        }
        if request.level < 3
            && self
                .approval_mode
                .as_ref()
                .is_some_and(|mode| mode() == ApprovalMode::Auto)
        {
            return Ok(true);
        }
        if let Some(prompt) = &self.prompt {
            return Ok(prompt(request).await);
        }
        let Some(broker) = &self.broker else {
            return Ok(false);
        };

        let context = ApprovalContext::Browser(BrowserInteractionContext {
            kind: BrowserInteractionKind::Browser,
            origin: request.origin.clone(),
            session_id: request.session_id.clone(),
            page_id: request.page_id.clone(),
        });
        let mut payload = Map::new();
        payload.insert("action".to_owned(), Value::String(request.action.clone()));
        payload.insert("level".to_owned(), Value::from(request.level));
        payload.insert("origin".to_owned(), Value::String(request.origin.clone()));
        if let Some(strategy) = &request.locator_strategy {
            payload.insert(
                "locatorStrategy".to_owned(),
                Value::String(strategy.clone()),
            );
        }
        if let Some(script) = &request.preview_script {
            payload.insert("previewScript".to_owned(), Value::String(script.clone()));
            payload.insert(
                "previewTruncated".to_owned(),
                Value::Bool(request.preview_truncated),
            );
        }
        let pending = broker.request_with(
            self.timeout_ms.unwrap_or(30_000),
            Some(context),
            Some(payload),
        );
        match pending.decision.await {
            ProviderApprovalDecision::Cancel => Err(BrowserServiceError::new(
                BrowserActionErrorCode::ApprovalTimeout,
                "Browser approval was not resolved within the timeout.",
            )),
            ProviderApprovalDecision::Decline => Ok(false),
            ProviderApprovalDecision::Accept => Ok(true),
            ProviderApprovalDecision::AcceptForSession => {
                self.grant_session(&request.session_id);
                if let Some(hook) = &self.on_grant {
                    hook(request.session_id.clone(), request);
                }
                Ok(true)
            }
        }
    }

    pub fn grant_session(&self, session_id: &str) {
        let mut granted = lock(&self.granted_sessions);
        if !granted.iter().any(|granted| granted == session_id) {
            granted.push(session_id.to_owned());
        }
    }

    pub fn is_session_granted(&self, session_id: &str) -> bool {
        lock(&self.granted_sessions)
            .iter()
            .any(|granted| granted == session_id)
    }

    /// Closing or idling out a session must also end its consent lifetime.
    pub fn revoke_session(&self, session_id: &str) {
        lock(&self.granted_sessions).retain(|granted| granted != session_id);
    }

    pub fn granted_session_ids(&self) -> Vec<String> {
        lock(&self.granted_sessions).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use coterm_core::{ApprovalSignal, ApprovalSignalState};
    use tokio::time::{advance, sleep};

    use super::*;

    fn request(level: u8) -> BrowserApprovalRequest {
        BrowserApprovalRequest::new(
            if level == 3 { "evaluate" } else { "upload" },
            level,
            "s1",
            "p1",
            "https://example.com",
        )
    }

    #[tokio::test]
    async fn safe_and_auto_level_two_actions_do_not_touch_broker_or_prompt() {
        let prompt_calls = Arc::new(AtomicUsize::new(0));
        let calls = prompt_calls.clone();
        let service = BrowserApprovalService::new()
            .with_approval_mode_provider(|| ApprovalMode::Auto)
            .with_prompt(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { false }
            });
        assert!(service.request(request(1)).await.unwrap());
        assert!(service.request(request(2)).await.unwrap());
        assert!(!service.request(request(3)).await.unwrap());
        assert_eq!(prompt_calls.load(Ordering::SeqCst), 1);
        assert!(
            !BrowserApprovalService::new()
                .request(request(2))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn broker_payload_has_browser_context_and_bounded_script_metadata() {
        let broker = ApprovalBroker::new();
        let signals = Arc::new(Mutex::new(Vec::<ApprovalSignal>::new()));
        let recorded = signals.clone();
        let unsubscribe = broker.on_signal(move |signal| {
            lock(&recorded).push(signal);
        });
        let service = BrowserApprovalService::new()
            .with_broker(broker.clone())
            .with_timeout_ms(60_000);
        let mut high = request(3);
        high.locator_strategy = Some("css".to_owned());
        high.preview_script = Some("document.title".to_owned());
        high.preview_truncated = false;
        let waiting = tokio::spawn({
            let service = service.clone();
            async move { service.request(high).await }
        });
        tokio::task::yield_now().await;
        let pending = {
            let signals = lock(&signals);
            assert_eq!(signals.len(), 1);
            let pending = &signals[0];
            assert_eq!(pending.state, ApprovalSignalState::Pending);
            let Some(ApprovalContext::Browser(context)) = &pending.context else {
                panic!("browser context required");
            };
            assert_eq!(context.session_id, "s1");
            assert_eq!(context.page_id, "p1");
            let payload = pending.payload.as_ref().unwrap();
            assert_eq!(payload["previewScript"], "document.title");
            assert_eq!(payload["previewTruncated"], false);
            pending.request_id.clone()
        };
        broker.resolve(&pending, ProviderApprovalDecision::Decline);
        assert!(!waiting.await.unwrap().unwrap());
        unsubscribe();
    }

    #[tokio::test]
    async fn session_grant_skips_future_level_three_and_dies_on_revoke() {
        let broker = ApprovalBroker::new();
        let auto_approved = Arc::new(Mutex::new(Vec::<String>::new()));
        let grants = Arc::new(Mutex::new(Vec::<String>::new()));
        let service = BrowserApprovalService::new()
            .with_broker(broker.clone())
            .with_auto_approve_hook({
                let auto_approved = auto_approved.clone();
                move |request| lock(&auto_approved).push(request.action)
            })
            .with_grant_hook({
                let grants = grants.clone();
                move |session, _| lock(&grants).push(session)
            });
        let pending = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured = pending.clone();
        let unsubscribe = broker.on_signal(move |signal| {
            if signal.state == ApprovalSignalState::Pending {
                lock(&captured).push(signal.request_id);
            }
        });
        let first = tokio::spawn({
            let service = service.clone();
            async move { service.request(request(2)).await }
        });
        tokio::task::yield_now().await;
        let id = lock(&pending).first().unwrap().clone();
        broker.resolve(&id, ProviderApprovalDecision::AcceptForSession);
        assert!(first.await.unwrap().unwrap());
        assert_eq!(lock(&grants).as_slice(), ["s1"]);
        assert_eq!(service.granted_session_ids(), ["s1"]);
        assert!(service.request(request(3)).await.unwrap());
        assert_eq!(lock(&auto_approved).as_slice(), ["evaluate"]);

        service.revoke_session("s1");
        assert!(!service.is_session_granted("s1"));
        let denied = tokio::spawn({
            let service = service.clone();
            async move { service.request(request(3)).await }
        });
        tokio::task::yield_now().await;
        let ids = lock(&pending).clone();
        let id = ids.last().unwrap();
        broker.resolve(id, ProviderApprovalDecision::Decline);
        assert!(!denied.await.unwrap().unwrap());
        unsubscribe();
    }

    #[tokio::test(start_paused = true)]
    async fn broker_timeout_is_distinct_from_a_human_denial() {
        let broker = ApprovalBroker::new();
        let service = BrowserApprovalService::new()
            .with_broker(broker)
            .with_timeout_ms(25);
        let waiting = tokio::spawn(async move { service.request(request(2)).await });
        tokio::task::yield_now().await;
        advance(Duration::from_millis(25)).await;
        sleep(Duration::ZERO).await;
        assert_eq!(
            waiting.await.unwrap().unwrap_err().code,
            BrowserActionErrorCode::ApprovalTimeout
        );
    }
}
