//! Speculative warmup is restricted to the user's exact loopback STT server.
//! It contains only generated silence, never microphone or transcript data.

use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use reqwest::multipart;
use serde::Deserialize;
use tokio::task::JoinHandle;
use url::Url;

pub const VOICE_KEEPALIVE_INTERVAL_MS: u64 = 240_000;
pub const VOICE_KEEPALIVE_STARTUP_DELAY_MS: u64 = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceServerHealth {
    pub loaded: bool,
    pub model: Option<String>,
}

#[async_trait]
pub trait VoiceWarmupTransport: Send + Sync {
    async fn health(&self, url: &Url) -> Result<VoiceServerHealth, String>;
    async fn post_silence(&self, url: &Url, model: &str, wav: Vec<u8>) -> Result<(), String>;
}

#[derive(Default)]
pub struct ReqwestVoiceWarmupTransport {
    client: reqwest::Client,
}

#[async_trait]
impl VoiceWarmupTransport for ReqwestVoiceWarmupTransport {
    async fn health(&self, url: &Url) -> Result<VoiceServerHealth, String> {
        #[derive(Deserialize)]
        struct HealthBody {
            ok: Option<bool>,
            loaded: Option<bool>,
            model: Option<serde_json::Value>,
        }

        let response = self
            .client
            .get(url.join("/health").map_err(|error| error.to_string())?)
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err("Local dictation health endpoint returned an error.".to_owned());
        }
        let body: HealthBody = response.json().await.map_err(|error| error.to_string())?;
        let loaded = body
            .loaded
            .filter(|_| body.ok == Some(true))
            .ok_or_else(|| "Invalid local dictation health response.".to_owned())?;
        let model = body.model.and_then(|value| match value {
            serde_json::Value::String(model) if !model.is_empty() => Some(model),
            _ => None,
        });
        Ok(VoiceServerHealth { loaded, model })
    }

    async fn post_silence(&self, url: &Url, model: &str, wav: Vec<u8>) -> Result<(), String> {
        let file = multipart::Part::bytes(wav)
            .file_name("warmup.wav")
            .mime_str("audio/wav")
            .map_err(|error| error.to_string())?;
        let form = multipart::Form::new()
            .part("file", file)
            .text("model", model.to_owned())
            .text("model_name", model.to_owned())
            .text("language", "zh");
        self.client
            .post(
                url.join("/v1/audio/transcriptions")
                    .map_err(|error| error.to_string())?,
            )
            .multipart(form)
            .timeout(std::time::Duration::from_secs(90))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        // Warmup deliberately does not interpret provider status or text.
        Ok(())
    }
}

type PendingWarm = Shared<BoxFuture<'static, ()>>;

#[derive(Clone)]
pub struct LocalVoiceWarmup {
    transport: Arc<dyn VoiceWarmupTransport>,
    pending: Arc<Mutex<Option<PendingWarm>>>,
}

impl Default for LocalVoiceWarmup {
    fn default() -> Self {
        Self::with_transport(Arc::new(ReqwestVoiceWarmupTransport::default()))
    }
}

impl LocalVoiceWarmup {
    pub fn with_transport(transport: Arc<dyn VoiceWarmupTransport>) -> Self {
        Self {
            transport,
            pending: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn warm(&self, server_url: &str) {
        if !is_local_dictation_server(server_url) {
            return;
        }
        let future = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pending) = pending.as_ref() {
                pending.clone()
            } else {
                let transport = self.transport.clone();
                let url = server_url.to_owned();
                let future = tokio::spawn(async move {
                    if let Ok(health) = transport
                        .health(&Url::parse(&url).expect("guarded URL"))
                        .await
                        && !health.loaded
                        && let Some(model) = health.model
                    {
                        let _ = transport
                            .post_silence(
                                &Url::parse(&url).expect("guarded URL"),
                                &model,
                                silent_wav(),
                            )
                            .await;
                    }
                })
                .map(|_| ())
                .boxed()
                .shared();
                *pending = Some(future.clone());
                future
            }
        };
        future.await;
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    pub fn is_warming(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// One keepalive inference. A loaded model is still pinged because the
    /// inference resets the local server's idle timer.
    pub async fn keepalive_once(&self, server_url: &str, fallback_model: &str) -> bool {
        if !is_local_dictation_server(server_url) {
            return false;
        }
        let url = Url::parse(server_url).expect("guarded URL");
        let Ok(health) = self.transport.health(&url).await else {
            return false;
        };
        let Some(model) = health.model.or_else(|| {
            let fallback = fallback_model.trim();
            (!fallback.is_empty()).then(|| fallback.to_owned())
        }) else {
            return false;
        };
        self.transport
            .post_silence(&url, &model, silent_wav())
            .await
            .is_ok()
    }

    pub fn start_keepalive(
        self: &Arc<Self>,
        get_target: impl Fn() -> VoiceKeepaliveTarget + Send + Sync + 'static,
        interval_ms: Option<u64>,
        startup_delay_ms: Option<u64>,
    ) -> VoiceKeepalive {
        let service = self.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(
                startup_delay_ms.unwrap_or(VOICE_KEEPALIVE_STARTUP_DELAY_MS),
            ))
            .await;
            let mut last_reachable = None;
            loop {
                let target = get_target();
                if !target.server_url.trim().is_empty()
                    && is_local_dictation_server(&target.server_url)
                    && !service.is_warming()
                {
                    let reachable = service
                        .keepalive_once(&target.server_url, &target.model)
                        .await;
                    if last_reachable != Some(reachable) {
                        if reachable {
                            tracing::info!(
                                target: "coterm::voice",
                                host = "127.0.0.1:8766",
                                "Local dictation server is warm and held"
                            );
                        } else {
                            tracing::warn!(
                                target: "coterm::voice",
                                host = "127.0.0.1:8766",
                                "Local dictation server did not answer a keep-alive ping"
                            );
                        }
                        last_reachable = Some(reachable);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(
                    interval_ms.unwrap_or(VOICE_KEEPALIVE_INTERVAL_MS),
                ))
                .await;
            }
        });
        VoiceKeepalive { task }
    }
}

pub fn is_local_dictation_server(server_url: &str) -> bool {
    Url::parse(server_url).is_ok_and(|url| {
        url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port() == Some(8766)
    })
}

/// RIFF/WAVE, mono, signed 16-bit PCM at 16 kHz for exactly 100 ms.
pub fn silent_wav() -> Vec<u8> {
    let mut wav = vec![0_u8; 44 + 3_200];
    let riff_size = wav.len() as u32 - 8;
    wav[0..4].copy_from_slice(b"RIFF");
    wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
    wav[8..12].copy_from_slice(b"WAVE");
    wav[12..16].copy_from_slice(b"fmt ");
    wav[16..20].copy_from_slice(&16_u32.to_le_bytes());
    wav[20..22].copy_from_slice(&1_u16.to_le_bytes());
    wav[22..24].copy_from_slice(&1_u16.to_le_bytes());
    wav[24..28].copy_from_slice(&16_000_u32.to_le_bytes());
    wav[28..32].copy_from_slice(&32_000_u32.to_le_bytes());
    wav[32..34].copy_from_slice(&2_u16.to_le_bytes());
    wav[34..36].copy_from_slice(&16_u16.to_le_bytes());
    wav[36..40].copy_from_slice(b"data");
    wav[40..44].copy_from_slice(&3_200_u32.to_le_bytes());
    wav
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceKeepaliveTarget {
    pub server_url: String,
    pub model: String,
}

pub struct VoiceKeepalive {
    task: JoinHandle<()>,
}

impl Drop for VoiceKeepalive {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn warm_local_voice(server_url: &str) {
    static WARMUP: OnceLock<LocalVoiceWarmup> = OnceLock::new();
    WARMUP
        .get_or_init(LocalVoiceWarmup::default)
        .warm(server_url)
        .await;
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use async_trait::async_trait;

    use super::*;

    struct MockTransport {
        loaded: bool,
        health_calls: AtomicUsize,
        post_calls: AtomicUsize,
        fail: bool,
    }

    #[async_trait]
    impl VoiceWarmupTransport for MockTransport {
        async fn health(&self, _url: &Url) -> Result<VoiceServerHealth, String> {
            self.health_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err("offline".to_owned());
            }
            Ok(VoiceServerHealth {
                loaded: self.loaded,
                model: Some("large-v3".to_owned()),
            })
        }

        async fn post_silence(&self, _url: &Url, _model: &str, wav: Vec<u8>) -> Result<(), String> {
            assert_eq!(wav, silent_wav());
            tokio::task::yield_now().await;
            self.post_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn transcribe_and_read_aloud_cold_warm_is_single_flight_and_failure_safe() {
        let transport = Arc::new(MockTransport {
            loaded: false,
            health_calls: AtomicUsize::new(0),
            post_calls: AtomicUsize::new(0),
            fail: false,
        });
        let warmup = LocalVoiceWarmup::with_transport(transport.clone());
        tokio::join!(
            warmup.warm("http://127.0.0.1:8766/v1"),
            warmup.warm("http://127.0.0.1:8766/v1")
        );
        assert_eq!(transport.health_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.post_calls.load(Ordering::SeqCst), 1);

        let failing = Arc::new(MockTransport {
            loaded: false,
            health_calls: AtomicUsize::new(0),
            post_calls: AtomicUsize::new(0),
            fail: true,
        });
        LocalVoiceWarmup::with_transport(failing)
            .warm("http://127.0.0.1:8766")
            .await;
    }

    #[tokio::test]
    async fn transcribe_and_read_aloud_keepalive_pings_loaded_model_and_schedules() {
        let transport = Arc::new(MockTransport {
            loaded: true,
            health_calls: AtomicUsize::new(0),
            post_calls: AtomicUsize::new(0),
            fail: false,
        });
        let warmup = Arc::new(LocalVoiceWarmup::with_transport(transport.clone()));
        assert!(
            warmup
                .keepalive_once("http://127.0.0.1:8766", "fallback")
                .await
        );
        assert_eq!(transport.post_calls.load(Ordering::SeqCst), 1);
        assert!(
            !warmup
                .keepalive_once("https://127.0.0.1:8766", "fallback")
                .await
        );
        assert_eq!(transport.health_calls.load(Ordering::SeqCst), 1);

        let keepalive = warmup.start_keepalive(
            || VoiceKeepaliveTarget {
                server_url: "http://127.0.0.1:8766".to_owned(),
                model: "large-v3".to_owned(),
            },
            Some(10),
            Some(5),
        );
        tokio::time::timeout(std::time::Duration::from_millis(100), async {
            while transport.health_calls.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("keepalive startup tick");
        drop(keepalive);
        let stopped = transport.health_calls.load(Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(transport.health_calls.load(Ordering::SeqCst), stopped);
    }
}
