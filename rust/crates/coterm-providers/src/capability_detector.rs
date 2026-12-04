//! Bounded provider capability and liveness detection.
//!
//! A static alias catalog never marks an unlisted/retired route online: only
//! the shared catalog or an observed model/CLI response can do that. Live-work
//! quotas, caches and process timeouts are owned by one detector instance.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{process::Command, sync::Notify};

use crate::{
    agent_options::{AgentHarness, AgentOption, derive_agent_options},
    executables::{CliName, resolve_cli_executable},
    model_families::{ResolvedModelFamily, resolve_model_family},
    profiles_config::ProfileTable,
};

pub const PROXY_MODELS_TTL_MS: u64 = 45_000;
pub const MODEL_PING_TTL_MS: u64 = 90_000;
pub const CLI_PROBE_TTL_MS: u64 = 120_000;
pub const PROXY_MODELS_TIMEOUT_MS: u64 = 4_000;
pub const MODEL_PING_TIMEOUT_MS: u64 = 5_000;
pub const PING_CONCURRENCY: usize = 3;
pub const PING_BUDGET_PER_CALL: usize = 6;
pub const OFFLINE_CATALOG_TTL_MS: u64 = 20_000;

#[derive(Clone, Debug, Default)]
pub struct DetectProvidersInput {
    pub proxy_url: String,
    pub auth_token: String,
    pub profiles: Option<ProfileTable>,
    pub custom_profiles: Option<ProfileTable>,
    pub options: Option<Vec<AgentOption>>,
    pub force: bool,
    pub focus: Option<Vec<String>>,
    pub now_ms: Option<u64>,
    pub cli_cooldown_ms: Option<u64>,
}

impl DetectProvidersInput {
    pub fn new(proxy_url: impl Into<String>, auth_token: impl Into<String>) -> Self {
        Self {
            proxy_url: proxy_url.into(),
            auth_token: auth_token.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProbeState {
    Online,
    RateLimited,
    Offline,
    Retired,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderProbeSource {
    Cli,
    Proxy,
    Direct,
    Inherited,
    Registry,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    pub sessions: bool,
    pub structured_events: bool,
    pub tools: bool,
    pub mcp: bool,
    pub skills: bool,
    pub images: bool,
    pub approvals: bool,
    pub token_usage: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub id: String,
    pub label: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_label: Option<String>,
    pub version: Option<String>,
    pub installed: bool,
    pub authenticated: Option<bool>,
    pub online: bool,
    pub state: ProviderProbeState,
    pub source: ProviderProbeSource,
    pub checked_at: u64,
    pub detail: String,
    pub capabilities: ProviderCapabilities,
}

#[derive(Clone, Debug)]
pub struct ProbeResult {
    pub state: ProviderProbeState,
    pub detail: String,
    pub confirmed: bool,
    pub checked_at: u64,
}

#[derive(Clone, Debug)]
struct ProxyCatalog {
    online: bool,
    aliases: HashSet<String>,
    result: ProbeResult,
}

#[derive(Clone, Debug, Default)]
struct CommandResult {
    ok: bool,
    output: String,
}

#[derive(Clone, Debug, Default)]
struct CliSet {
    claude: CommandResult,
    codex: CommandResult,
    gemini: CommandResult,
    agy: CommandResult,
    claude_auth: Option<bool>,
    codex_auth: bool,
}

#[derive(Clone)]
struct CatalogCache {
    key: String,
    expires_at: u64,
    value: ProxyCatalog,
}

#[derive(Clone)]
struct CliCache {
    at: u64,
    value: CliSet,
}

#[derive(Clone)]
struct ProbeCache {
    expires_at: u64,
    value: ProbeResult,
}

#[derive(Default)]
struct CacheState {
    probes: HashMap<String, ProbeCache>,
    in_flight: HashMap<String, Arc<Notify>>,
    catalog: Option<CatalogCache>,
    cli: Option<CliCache>,
    ping_cursor: usize,
}

pub struct ProviderDetector {
    client: reqwest::Client,
    cache: Mutex<CacheState>,
    cli_executables: BTreeMap<CliName, PathBuf>,
}

impl Default for ProviderDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderDetector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("the provider HTTP client configuration must be valid"),
            cache: Mutex::new(CacheState::default()),
            cli_executables: CliName::ALL
                .into_iter()
                .map(|name| (name, resolve_cli_executable(name)))
                .collect(),
        }
    }

    #[cfg(test)]
    fn with_cli_executables(executables: BTreeMap<CliName, PathBuf>) -> Self {
        Self {
            cli_executables: executables,
            ..Self::new()
        }
    }

    pub fn reset_provider_probe_cache(&self) {
        *self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = CacheState::default();
    }

    pub async fn detect_providers(
        &self,
        input: DetectProvidersInput,
    ) -> Result<Vec<ProviderStatus>, String> {
        let now = input.now_ms.unwrap_or_else(current_time_ms);
        let options = match &input.options {
            Some(options) if !options.is_empty() => options.clone(),
            _ => derive_agent_options(input.custom_profiles.as_ref())?,
        };
        let cli = self.cli_set(&input, now).await;
        let catalog = self.proxy_catalog(&input, now).await;

        let mut plans = BTreeMap::<String, ProbePlan>::new();
        let mut rows = Vec::with_capacity(options.len());
        for option in options {
            let family = resolve_model_family(option.model().or(Some(&option.id)));
            let plan = self.plan_route(&option, &family, &input, &catalog);
            let plan = plan.map(|plan| {
                plans
                    .entry(plan.key.clone())
                    .and_modify(|existing| {
                        if !existing.members.contains(&option.id) {
                            existing.members.push(option.id.clone());
                        }
                    })
                    .or_insert(plan)
                    .clone()
            });
            rows.push(Row {
                option,
                family,
                plan,
            });
        }

        let targets = self.select_probe_targets(
            plans
                .values()
                .filter(|plan| plan.kind == ProbeKind::Ping)
                .cloned()
                .collect(),
            &input
                .focus
                .clone()
                .unwrap_or_default()
                .into_iter()
                .collect(),
            now,
        );
        let probed = stream::iter(targets.into_iter().map(|plan| async move {
            let result = self
                .ping_model(&plan.base_url, &plan.auth_token, &plan.model, now)
                .await;
            (plan.key, result)
        }))
        .buffer_unordered(PING_CONCURRENCY)
        .collect::<HashMap<_, _>>()
        .await;
        for plan in plans.values_mut() {
            if let Some(result) = probed.get(&plan.key) {
                plan.result = Some(result.clone());
            }
            for row in &mut rows {
                if row
                    .plan
                    .as_ref()
                    .is_some_and(|row_plan| row_plan.key == plan.key)
                {
                    row.plan = Some(plan.clone());
                }
            }
        }
        let council = summarize_council(plans.values(), now, &catalog);
        Ok(rows
            .into_iter()
            .map(|row| build_status(row, &input, &cli, &catalog, council.as_ref(), now))
            .collect())
    }

    async fn cli_set(&self, input: &DetectProvidersInput, now: u64) -> CliSet {
        let cooldown = input.cli_cooldown_ms.unwrap_or(CLI_PROBE_TTL_MS);
        if !input.force
            && let Some(cache) = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .cli
                .clone()
            && now.saturating_sub(cache.at) < cooldown
        {
            return cache.value;
        }
        let (claude, codex, gemini, agy, claude_auth, codex_auth) = tokio::join!(
            self.run_command(CliName::Claude, &["--version"]),
            self.run_command(CliName::Codex, &["--version"]),
            self.run_command(CliName::Gemini, &["--version"]),
            self.run_command(CliName::Agy, &["--version"]),
            self.run_command(CliName::Claude, &["auth", "status", "--json"]),
            self.run_command(CliName::Codex, &["login", "status"]),
        );
        let value = CliSet {
            claude,
            codex,
            gemini,
            agy,
            claude_auth: parse_claude_auth(&claude_auth.output),
            codex_auth: codex_auth.ok && codex_auth.output.to_lowercase().contains("logged in"),
        };
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cli = Some(CliCache {
            at: now,
            value: value.clone(),
        });
        value
    }

    async fn run_command(&self, name: CliName, args: &[&str]) -> CommandResult {
        let executable = self
            .cli_executables
            .get(&name)
            .cloned()
            .unwrap_or_else(|| resolve_cli_executable(name));
        let mut command = Command::new(executable).no_console_window();
        command
            .args(args)
            .env_clear()
            .envs(sanitized_child_environment(std::env::vars()))
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        match tokio::time::timeout(Duration::from_millis(8_000), command.output()).await {
            Ok(Ok(output)) => CommandResult {
                ok: output.status.success(),
                output: String::from_utf8_lossy(&[output.stdout, output.stderr].concat())
                    .trim()
                    .to_owned(),
            },
            Ok(Err(_)) | Err(_) => CommandResult::default(),
        }
    }

    async fn proxy_catalog(&self, input: &DetectProvidersInput, now: u64) -> ProxyCatalog {
        let base_url = norm(&input.proxy_url);
        let key = format!("{base_url}|{}", digest(&input.auth_token));
        if !input.force
            && let Some(cache) = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .catalog
                .clone()
            && cache.key == key
            && cache.expires_at > now
        {
            return cache.value;
        }
        let value = match self
            .client
            .get(format!("{base_url}/v1/models"))
            .header("x-api-key", &input.auth_token)
            .header("authorization", format!("Bearer {}", input.auth_token))
            .timeout(Duration::from_millis(PROXY_MODELS_TIMEOUT_MS))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                let checked_at = now;
                match response.json::<Value>().await {
                    Ok(parsed) => {
                        let aliases = parsed
                            .get("data")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                            .map(|id| id.trim().to_lowercase())
                            .collect::<HashSet<_>>();
                        ProxyCatalog {
                            online: true,
                            result: ProbeResult {
                                state: ProviderProbeState::Online,
                                detail: format!(
                                    "橋接 proxy 在線（{} 個別名）。",
                                    if aliases.is_empty() {
                                        "?".to_owned()
                                    } else {
                                        aliases.len().to_string()
                                    }
                                ),
                                confirmed: true,
                                checked_at,
                            },
                            aliases,
                        }
                    }
                    Err(_) => offline_catalog(now),
                }
            }
            _ => offline_catalog(now),
        };
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .catalog = Some(CatalogCache {
            key,
            value: value.clone(),
            expires_at: now
                + if value.online {
                    PROXY_MODELS_TTL_MS
                } else {
                    OFFLINE_CATALOG_TTL_MS
                },
        });
        value
    }

    fn plan_route(
        &self,
        option: &AgentOption,
        family: &ResolvedModelFamily,
        input: &DetectProvidersInput,
        catalog: &ProxyCatalog,
    ) -> Option<ProbePlan> {
        if !option.local
            || option.harness == AgentHarness::Other
            || option.id == "council"
            || family.retired
        {
            return None;
        }
        let model = option
            .model()
            .unwrap_or(&family.canonical)
            .trim()
            .to_owned();
        let base_url = profile_base_url(&option.id, input);
        let auth_token = profile_auth_token(&option.id, input);
        let listed = catalog.aliases.contains(&norm(&model))
            || catalog.aliases.contains(&norm(&family.canonical));
        if !catalog.online {
            return Some(ProbePlan {
                key: format!("down:{base_url}"),
                kind: ProbeKind::ProxyDown,
                base_url,
                auth_token,
                model,
                members: vec![option.id.clone()],
                note: None,
                result: Some(catalog.result.clone()),
            });
        }
        if family.known && listed && base_url == norm(&input.proxy_url) {
            return Some(ProbePlan {
                key: format!("catalog:{}|{}", norm(&input.proxy_url), family.canonical),
                kind: ProbeKind::Catalog,
                base_url,
                auth_token,
                model,
                members: vec![option.id.clone()],
                note: None,
                result: Some(catalog.result.clone()),
            });
        }
        Some(ProbePlan {
            key: format!("ping:{}|{}", norm(&base_url), family.canonical),
            kind: ProbeKind::Ping,
            base_url: norm(&base_url),
            auth_token,
            model,
            members: vec![option.id.clone()],
            note: (!listed)
                .then(|| "proxy 別名表查無此模型名（可能尚未登記或已換代）。".to_owned()),
            result: None,
        })
    }

    fn select_probe_targets(
        &self,
        plans: Vec<ProbePlan>,
        focus: &HashSet<String>,
        now: u64,
    ) -> Vec<ProbePlan> {
        let stale = plans
            .into_iter()
            .filter(|plan| !self.is_ping_fresh(&plan.base_url, &plan.auth_token, &plan.model, now))
            .collect::<Vec<_>>();
        if stale.is_empty() {
            return Vec::new();
        }
        let mut head = stale
            .iter()
            .filter(|plan| plan.members.iter().any(|id| focus.contains(id)))
            .take(PING_BUDGET_PER_CALL)
            .cloned()
            .collect::<Vec<_>>();
        let rest = stale
            .iter()
            .filter(|plan| !plan.members.iter().any(|id| focus.contains(id)))
            .cloned()
            .collect::<Vec<_>>();
        let mut state = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let start = if rest.is_empty() {
            0
        } else {
            state.ping_cursor % rest.len()
        };
        state.ping_cursor = if rest.is_empty() {
            0
        } else {
            (start + 1) % rest.len()
        };
        drop(state);
        let slots = PING_BUDGET_PER_CALL.saturating_sub(head.len());
        head.extend(rotate(rest, start).into_iter().take(slots));
        head
    }

    fn is_ping_fresh(&self, base_url: &str, auth_token: &str, model: &str, now: u64) -> bool {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .probes
            .get(&ping_cache_key(base_url, auth_token, model))
            .is_some_and(|cached| cached.expires_at > now)
    }

    async fn ping_model(
        &self,
        base_url: &str,
        auth_token: &str,
        model: &str,
        now: u64,
    ) -> ProbeResult {
        let key = ping_cache_key(base_url, auth_token, model);
        let notify = loop {
            enum PingOwnership {
                Wait(tokio::sync::futures::OwnedNotified),
                Owner(Arc<Notify>),
            }
            let ownership = {
                let mut cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(cached) = cache.probes.get(&key)
                    && cached.expires_at > now
                {
                    return cached.value.clone();
                }
                if let Some(pending) = cache.in_flight.get(&key) {
                    PingOwnership::Wait(Arc::clone(pending).notified_owned())
                } else {
                    let notify = Arc::new(Notify::new());
                    cache.in_flight.insert(key.clone(), Arc::clone(&notify));
                    PingOwnership::Owner(notify)
                }
            };
            match ownership {
                PingOwnership::Wait(pending) => pending.await,
                PingOwnership::Owner(notify) => break notify,
            }
        };
        let flight = PingFlight {
            cache: &self.cache,
            key: key.clone(),
            notify,
        };
        let value = match self
            .client
            .post(format!("{}/v1/messages", norm(base_url)))
            .header("content-type", "application/json")
            .header("x-api-key", auth_token)
            .body(
                serde_json::to_string(&json!({
                    "model": model,
                    "max_tokens": 1,
                    "messages": [{"role": "user", "content": "ping"}]
                }))
                .expect("the fixed provider ping must serialize"),
            )
            .timeout(Duration::from_millis(MODEL_PING_TIMEOUT_MS))
            .send()
            .await
        {
            Ok(response) => {
                let status = response.status().as_u16();
                let body = if response.status().is_success() {
                    String::new()
                } else {
                    response
                        .text()
                        .await
                        .map(|body| utf16_prefix(&body, 400))
                        .unwrap_or_default()
                };
                classify_ping(status, &body, now)
            }
            Err(error) => ProbeResult {
                state: ProviderProbeState::Offline,
                detail: format!("連線失敗：{error}"),
                confirmed: false,
                checked_at: now,
            },
        };
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .probes
            .insert(
                key.clone(),
                ProbeCache {
                    value: value.clone(),
                    expires_at: now
                        + if value.state == ProviderProbeState::Offline {
                            OFFLINE_CATALOG_TTL_MS
                        } else {
                            MODEL_PING_TTL_MS
                        },
                },
            );
        drop(flight);
        value
    }
}

struct PingFlight<'a> {
    cache: &'a Mutex<CacheState>,
    key: String,
    notify: Arc<Notify>,
}

impl Drop for PingFlight<'_> {
    fn drop(&mut self) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.in_flight.remove(&self.key);
        drop(cache);
        // A cancelled owner makes waiters redo the cache/ownership loop rather
        // than leaving an entry that can never complete.
        self.notify.notify_waiters();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProbeKind {
    Catalog,
    Ping,
    ProxyDown,
}

#[derive(Clone)]
struct ProbePlan {
    key: String,
    kind: ProbeKind,
    base_url: String,
    auth_token: String,
    model: String,
    members: Vec<String>,
    #[allow(dead_code)]
    note: Option<String>,
    result: Option<ProbeResult>,
}

struct Row {
    option: AgentOption,
    family: ResolvedModelFamily,
    plan: Option<ProbePlan>,
}

pub fn classify_ping(status: u16, body: &str, checked_at: u64) -> ProbeResult {
    if (200..300).contains(&status) {
        return ProbeResult {
            state: ProviderProbeState::Online,
            detail: "模型回應正常。".to_owned(),
            confirmed: true,
            checked_at,
        };
    }
    let quota = Regex::new(r"(?i)(429|quota|rate.?limit|limit exceeded|額度)").unwrap();
    if status == 429 || quota.is_match(body) {
        return ProbeResult {
            state: ProviderProbeState::RateLimited,
            detail: "今日額度用完（隔天重置後自動恢復）。".to_owned(),
            confirmed: false,
            checked_at,
        };
    }
    if status >= 500 {
        return ProbeResult {
            state: ProviderProbeState::Offline,
            detail: format!("上游錯誤 HTTP {status}。"),
            confirmed: false,
            checked_at,
        };
    }
    let unavailable = Regex::new(
        r"(?i)(invalid model|unknown model|no such model|not found|unavailable|下架|退役)",
    )
    .unwrap();
    if unavailable.is_match(body) {
        return ProbeResult {
            state: ProviderProbeState::Offline,
            detail: format!("這個模型現在找不到（HTTP {status}）。"),
            confirmed: false,
            checked_at,
        };
    }
    ProbeResult {
        state: ProviderProbeState::Online,
        detail: format!("路線已接通（HTTP {status}）。"),
        confirmed: true,
        checked_at,
    }
}

fn offline_catalog(now: u64) -> ProxyCatalog {
    ProxyCatalog {
        online: false,
        aliases: HashSet::new(),
        result: ProbeResult {
            state: ProviderProbeState::Offline,
            detail: "橋接 proxy 連不上（連別名表都拿不到）。".to_owned(),
            confirmed: false,
            checked_at: now,
        },
    }
}

fn summarize_council<'a>(
    plans: impl Iterator<Item = &'a ProbePlan>,
    now: u64,
    catalog: &ProxyCatalog,
) -> Option<ProbeResult> {
    let seats = plans
        .filter(|plan| plan.kind != ProbeKind::ProxyDown)
        .collect::<Vec<_>>();
    if seats.is_empty() {
        return (!catalog.online).then(|| ProbeResult {
            checked_at: now,
            ..catalog.result.clone()
        });
    }
    let online = seats.iter().any(|plan| {
        plan.result
            .as_ref()
            .is_some_and(|result| result.state == ProviderProbeState::Online)
    });
    let quota = seats.iter().any(|plan| {
        plan.result
            .as_ref()
            .is_some_and(|result| result.state == ProviderProbeState::RateLimited)
    });
    Some(ProbeResult {
        state: if online {
            ProviderProbeState::Online
        } else if quota {
            ProviderProbeState::RateLimited
        } else {
            ProviderProbeState::Offline
        },
        detail: if online {
            "免費席位至少一席回應正常，council 可開席。"
        } else if quota {
            "免費席位今日額度用完（隔天重置後自動恢復）。"
        } else {
            "免費席位全都叫不動，council 暫停開席。"
        }
        .to_owned(),
        confirmed: online,
        checked_at: now,
    })
}

fn build_status(
    row: Row,
    input: &DetectProvidersInput,
    cli: &CliSet,
    catalog: &ProxyCatalog,
    council: Option<&ProbeResult>,
    now: u64,
) -> ProviderStatus {
    let Row {
        option,
        family,
        plan,
    } = row;
    let capabilities = capabilities_for(&option);
    let status = |version: Option<String>,
                  installed: bool,
                  authenticated: Option<bool>,
                  online: bool,
                  state: ProviderProbeState,
                  source: ProviderProbeSource,
                  checked_at: u64,
                  detail: String| ProviderStatus {
        id: option.id.clone(),
        label: option.label.clone(),
        backend: family.canonical.clone(),
        backend_label: family.known.then(|| family.label.clone()),
        version,
        installed,
        authenticated,
        online,
        state,
        source,
        checked_at,
        detail,
        capabilities: capabilities.clone(),
    };
    if !option.local || option.harness == AgentHarness::Other {
        let local = local_probe(&option, cli);
        return status(
            local.version,
            local.installed,
            local.auth,
            local.state == ProviderProbeState::Online,
            local.state,
            ProviderProbeSource::Cli,
            now,
            local.detail,
        );
    }
    if option.id == "council" {
        let probe = council.cloned().unwrap_or_else(|| ProbeResult {
            checked_at: now,
            ..catalog.result.clone()
        });
        return status(
            Some("native-v1".to_owned()),
            cli.claude.ok,
            Some(probe.confirmed),
            probe.confirmed,
            probe.state,
            ProviderProbeSource::Inherited,
            probe.checked_at,
            probe.detail,
        );
    }
    if family.retired {
        return status(
            None,
            true,
            Some(false),
            false,
            ProviderProbeState::Retired,
            ProviderProbeSource::Registry,
            now,
            family
                .note
                .unwrap_or_else(|| "這個模型已永久下架。".to_owned()),
        );
    }
    let probe = plan
        .and_then(|plan| plan.result)
        .unwrap_or_else(|| ProbeResult {
            state: if catalog.online {
                ProviderProbeState::Unknown
            } else {
                ProviderProbeState::Offline
            },
            detail: if catalog.online {
                "本輪偵測額度已用罄，下次開啟清單會補偵測。".to_owned()
            } else {
                catalog.result.detail.clone()
            },
            confirmed: false,
            checked_at: now,
        });
    let source = if profile_base_url(&option.id, input) == norm(&input.proxy_url) {
        ProviderProbeSource::Proxy
    } else {
        ProviderProbeSource::Direct
    };
    status(
        None,
        true,
        Some(probe.confirmed),
        probe.confirmed,
        probe.state,
        source,
        probe.checked_at,
        probe.detail,
    )
}

struct LocalProbe {
    installed: bool,
    version: Option<String>,
    auth: Option<bool>,
    state: ProviderProbeState,
    detail: String,
}

fn local_probe(option: &AgentOption, cli: &CliSet) -> LocalProbe {
    if option.id == "agy" || option.id.starts_with("agy-") {
        return LocalProbe {
            installed: cli.agy.ok,
            version: (!cli.agy.output.is_empty()).then(|| cli.agy.output.clone()),
            auth: None,
            state: if cli.agy.ok {
                ProviderProbeState::Online
            } else {
                ProviderProbeState::Offline
            },
            detail: if cli.agy.ok {
                "Google Antigravity CLI 就緒（付費訂閱）。"
            } else {
                "找不到 AGY CLI。"
            }
            .to_owned(),
        };
    }
    if option.harness == AgentHarness::Other || option.id == "gemini" {
        return LocalProbe {
            installed: cli.gemini.ok,
            version: (!cli.gemini.output.is_empty()).then(|| cli.gemini.output.clone()),
            auth: cli.gemini.ok.then_some(true),
            state: if cli.gemini.ok {
                ProviderProbeState::Online
            } else {
                ProviderProbeState::Offline
            },
            detail: if cli.gemini.ok {
                "Gemini CLI 就緒（啟動時注入金鑰）。".to_owned()
            } else {
                "找不到 Gemini CLI。".to_owned()
            },
        };
    }
    if option.id == "codex-official" {
        let online = cli.codex.ok && cli.codex_auth;
        return LocalProbe {
            installed: cli.codex.ok,
            version: (!cli.codex.output.is_empty()).then(|| cli.codex.output.clone()),
            auth: cli.codex.ok.then_some(cli.codex_auth),
            state: if online {
                ProviderProbeState::Online
            } else {
                ProviderProbeState::Offline
            },
            detail: if !cli.codex.ok {
                "找不到 Codex CLI。"
            } else if cli.codex_auth {
                "Codex app-server 協定可用且已登入。"
            } else {
                "Codex 未登入。"
            }
            .to_owned(),
        };
    }
    let online = cli.claude.ok && cli.claude_auth == Some(true);
    LocalProbe {
        installed: cli.claude.ok,
        version: (!cli.claude.output.is_empty()).then(|| cli.claude.output.clone()),
        auth: cli.claude.ok.then_some(cli.claude_auth).flatten(),
        state: if online {
            ProviderProbeState::Online
        } else {
            ProviderProbeState::Offline
        },
        detail: if !cli.claude.ok {
            "找不到 Claude Code CLI。"
        } else if cli.claude_auth == Some(true) {
            "沿用既有 Claude Code 登入。"
        } else {
            "Claude Code 未登入（或 token 失效）。"
        }
        .to_owned(),
    }
}

fn capabilities_for(option: &AgentOption) -> ProviderCapabilities {
    if option.id == "council" {
        return ProviderCapabilities {
            sessions: false,
            structured_events: true,
            tools: false,
            mcp: false,
            skills: false,
            images: false,
            approvals: false,
            token_usage: false,
        };
    }
    match option.harness {
        AgentHarness::Codex => ProviderCapabilities {
            sessions: true,
            structured_events: true,
            tools: true,
            mcp: true,
            skills: true,
            images: false,
            approvals: true,
            token_usage: true,
        },
        AgentHarness::Other => ProviderCapabilities {
            sessions: true,
            structured_events: false,
            tools: true,
            mcp: true,
            skills: true,
            images: true,
            approvals: true,
            token_usage: false,
        },
        AgentHarness::Claude => ProviderCapabilities {
            sessions: true,
            structured_events: true,
            tools: true,
            mcp: true,
            skills: true,
            images: true,
            approvals: false,
            token_usage: true,
        },
    }
}

fn profile_base_url(profile_id: &str, input: &DetectProvidersInput) -> String {
    input
        .profiles
        .as_ref()
        .and_then(|profiles| profiles.get(profile_id))
        .and_then(|profile| profile.base_url.as_deref())
        .map(norm)
        .unwrap_or_else(|| norm(&input.proxy_url))
}

fn profile_auth_token(profile_id: &str, input: &DetectProvidersInput) -> String {
    input
        .profiles
        .as_ref()
        .and_then(|profiles| profiles.get(profile_id))
        .and_then(|profile| profile.auth_token.clone())
        .unwrap_or_else(|| input.auth_token.clone())
}

fn norm(value: &str) -> String {
    value.trim_end_matches('/').trim().to_lowercase()
}

fn digest(value: &str) -> String {
    let mut hash = 5_381_u32;
    for unit in value.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_add(hash)
            .wrapping_add(u32::from(unit));
    }
    base36(hash)
}

fn base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_owned();
    }
    let mut result = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        result.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        } as char);
        value /= 36;
    }
    result.iter().rev().collect()
}

fn ping_cache_key(base_url: &str, auth_token: &str, model: &str) -> String {
    format!(
        "ping:{}|{}|{}",
        norm(base_url),
        norm(model),
        digest(auth_token)
    )
}

fn parse_claude_auth(output: &str) -> Option<bool> {
    serde_json::from_str::<Value>(output)
        .ok()
        .and_then(|parsed| parsed.get("loggedIn").and_then(Value::as_bool))
}

fn rotate(items: Vec<ProbePlan>, start: usize) -> Vec<ProbePlan> {
    if items.is_empty() {
        return items;
    }
    let point = start % items.len();
    items[point..]
        .iter()
        .chain(&items[..point])
        .cloned()
        .collect()
}

fn current_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn utf16_prefix(value: &str, limit: usize) -> String {
    String::from_utf16_lossy(&value.encode_utf16().take(limit).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{
        Router,
        extract::State,
        response::IntoResponse,
        routing::{get, post},
    };
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    use crate::{
        agent_options::{AgentHarness, AgentOption},
        executables::CliName,
    };

    use super::{
        CliSet, CommandResult, DetectProvidersInput, ProviderDetector, ProviderProbeSource,
        ProviderProbeState, classify_ping, local_probe,
    };

    fn local(id: &str, model: &str) -> AgentOption {
        AgentOption::custom(id, Some(model.to_owned()), AgentHarness::Claude, true)
    }

    fn codex(id: &str, model: &str) -> AgentOption {
        AgentOption::custom(id, Some(model.to_owned()), AgentHarness::Codex, true)
    }

    #[derive(Clone)]
    struct Reply {
        status: u16,
        body: &'static str,
        delay_ms: u64,
    }

    impl Default for Reply {
        fn default() -> Self {
            Self {
                status: 200,
                body: "{}",
                delay_ms: 0,
            }
        }
    }

    #[derive(Clone, Default)]
    struct BridgeState {
        models: Arc<Mutex<Vec<String>>>,
        fail_models: Arc<Mutex<bool>>,
        reply: Arc<Mutex<Reply>>,
        calls: Arc<Mutex<Vec<String>>>,
        in_flight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
    }

    struct Bridge {
        url: String,
        state: BridgeState,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Bridge {
        async fn start(models: &[&str]) -> Self {
            let state = BridgeState {
                models: Arc::new(Mutex::new(
                    models.iter().map(|model| (*model).to_owned()).collect(),
                )),
                ..BridgeState::default()
            };
            let app = Router::new()
                .route("/v1/models", get(catalog))
                .route("/v1/messages", post(ping))
                .with_state(state.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let handle = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self { url, state, handle }
        }

        fn input(&self) -> DetectProvidersInput {
            DetectProvidersInput::new(&self.url, "test-token")
        }

        fn calls(&self, path: &str) -> Vec<String> {
            self.state
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.starts_with(path))
                .cloned()
                .collect()
        }
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn catalog(State(state): State<BridgeState>) -> impl IntoResponse {
        state.calls.lock().unwrap().push("/v1/models".to_owned());
        if *state.fail_models.lock().unwrap() {
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({})),
            );
        }
        let data = state
            .models
            .lock()
            .unwrap()
            .iter()
            .map(|id| serde_json::json!({"id": id}))
            .collect::<Vec<_>>();
        (
            axum::http::StatusCode::OK,
            axum::Json(serde_json::json!({"data": data})),
        )
    }

    async fn ping(State(state): State<BridgeState>, body: String) -> impl IntoResponse {
        let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        state.peak.fetch_max(current, Ordering::SeqCst);
        let model = serde_json::from_str::<serde_json::Value>(&body).unwrap()["model"]
            .as_str()
            .unwrap()
            .to_owned();
        state
            .calls
            .lock()
            .unwrap()
            .push(format!("/v1/messages:{model}"));
        let reply = state.reply.lock().unwrap().clone();
        if reply.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(reply.delay_ms)).await;
        }
        state.in_flight.fetch_sub(1, Ordering::SeqCst);
        (
            axum::http::StatusCode::from_u16(reply.status).unwrap(),
            reply.body,
        )
    }

    fn detector_without_clis() -> ProviderDetector {
        ProviderDetector::with_cli_executables(
            CliName::ALL
                .into_iter()
                .map(|name| {
                    (
                        name,
                        std::path::PathBuf::from(format!("/definitely-missing/{name:?}")),
                    )
                })
                .collect(),
        )
    }

    #[tokio::test]
    async fn profiles_and_detection_catalog_lists_hot_profiles_without_extra_pings() {
        let bridge = Bridge::start(&["my-kimi", "my-glm-flash"]).await;
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(vec![local("claude-local-big", "my-kimi")]);
        input.now_ms = Some(1_000);
        let rows = detectors.detect_providers(input).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].backend, "my-kimi");
        assert_eq!(rows[0].state, ProviderProbeState::Online);
        assert!(rows[0].online && rows[0].installed);
        assert_eq!(rows[0].authenticated, Some(true));
        assert!(bridge.calls("/v1/messages").is_empty());
        assert_eq!(rows[0].checked_at, 1_000);
    }

    #[tokio::test]
    async fn profiles_and_detection_retired_models_are_never_pinged_or_online() {
        let bridge = Bridge::start(&["my-glm-max", "my-glm-flash"]).await;
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(vec![local("claude-local-max", "my-glm-max")]);
        let rows = detectors.detect_providers(input).await.unwrap();
        assert_eq!(rows[0].state, ProviderProbeState::Retired);
        assert_eq!(rows[0].source, ProviderProbeSource::Registry);
        assert!(!rows[0].online);
        assert!(rows[0].detail.contains("my-glm-flash"));
        assert!(bridge.calls("/v1/messages").is_empty());
    }

    #[tokio::test]
    async fn profiles_and_detection_shared_routes_are_probed_once_and_cached() {
        let bridge = Bridge::start(&["my-glm-flash"]).await;
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(vec![
            local("claude-new", "brand-new-model"),
            codex("codex-new", "brand-new-model"),
            local("claude-old-glm", "my-glm-flash"),
            codex("codex-old-glm", "my-glm-flash"),
        ]);
        input.now_ms = Some(1_000);
        let first = detectors.detect_providers(input.clone()).await.unwrap();
        assert_eq!(
            first
                .iter()
                .filter(|row| row.backend == "brand-new-model")
                .count(),
            2
        );
        assert_eq!(bridge.calls("/v1/messages:brand-new-model").len(), 1);
        assert!(bridge.calls("/v1/messages:my-glm-flash").is_empty());
        assert!(
            first
                .iter()
                .filter(|row| row.backend == "my-glm-flash")
                .all(|row| row.online)
        );

        let after_first = bridge.state.calls.lock().unwrap().len();
        detectors.detect_providers(input.clone()).await.unwrap();
        assert_eq!(bridge.state.calls.lock().unwrap().len(), after_first);
        input.now_ms = Some(301_000);
        detectors.detect_providers(input).await.unwrap();
        assert!(bridge.state.calls.lock().unwrap().len() > after_first);
    }

    #[tokio::test]
    async fn profiles_and_detection_quota_and_proxy_outage_have_distinct_states() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.reply.lock().unwrap() = Reply {
            status: 429,
            body: "daily quota exceeded",
            delay_ms: 0,
        };
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(vec![local("claude-quota", "quota-model")]);
        let quota = detectors
            .detect_providers(input.clone())
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(quota.state, ProviderProbeState::RateLimited);
        assert!(!quota.online);
        assert!(quota.detail.contains("額度"));

        *bridge.state.fail_models.lock().unwrap() = true;
        detectors.reset_provider_probe_cache();
        input.options = Some(vec![local("claude-local-main", "my-glm-flash")]);
        let offline = detectors
            .detect_providers(input)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(offline.state, ProviderProbeState::Offline);
        assert!(bridge.calls("/v1/messages:my-glm-flash").is_empty());
    }

    #[tokio::test]
    async fn profiles_and_detection_force_bypasses_catalog_ttl_and_caps_live_work() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.reply.lock().unwrap() = Reply {
            status: 200,
            body: "{}",
            delay_ms: 60,
        };
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(
            (0..12)
                .map(|index| local(&format!("claude-model-{index}"), &format!("model-{index}")))
                .collect(),
        );
        detectors.detect_providers(input.clone()).await.unwrap();
        assert_eq!(bridge.calls("/v1/models").len(), 1);
        assert_eq!(bridge.calls("/v1/messages").len(), 6);
        assert_eq!(bridge.state.peak.load(Ordering::SeqCst), 3);
        detectors.detect_providers(input.clone()).await.unwrap();
        assert_eq!(bridge.calls("/v1/models").len(), 1);
        input.force = true;
        detectors.detect_providers(input).await.unwrap();
        assert_eq!(bridge.calls("/v1/models").len(), 2);
    }

    #[tokio::test]
    async fn profiles_and_detection_focus_receives_the_first_ping_slot() {
        let bridge = Bridge::start(&[]).await;
        let detectors = detector_without_clis();
        let mut input = bridge.input();
        input.options = Some(
            (0..10)
                .map(|index| local(&format!("claude-model-{index}"), &format!("model-{index}")))
                .collect(),
        );
        input.focus = Some(vec!["claude-model-9".to_owned()]);
        detectors.detect_providers(input).await.unwrap();
        assert_eq!(
            bridge.calls("/v1/messages").first().map(String::as_str),
            Some("/v1/messages:model-9")
        );
    }

    #[tokio::test]
    async fn profiles_and_detection_cli_probe_hides_secret_environment_from_child() {
        const HELPER: &str = "COTERM_TEST_CAPABILITY_SANITIZED_HELPER";
        const SECRET: &str = "COTERM_TEST_SECRET_TOKEN";
        if std::env::var_os(HELPER).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "capability_detector::tests::profiles_and_detection_cli_probe_hides_secret_environment_from_child",
                    "--nocapture",
                ])
                .env(HELPER, "1")
                .env(SECRET, "capability-probe-secret")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "probe child failed\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let temp = TempDir::new().unwrap();
        #[cfg(unix)]
        let claude = {
            let path = temp.path().join("claude");
            std::fs::write(
                &path,
                "#!/bin/sh\nif [ \"${COTERM_TEST_SECRET_TOKEN+x}\" = x ]; then printf secret-leaked; else printf 'claude 1.2.3'; fi\n",
            )
            .unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
            std::fs::set_permissions(&path, permissions).unwrap();
            path
        };
        #[cfg(windows)]
        let claude = {
            let path = temp.path().join("claude.cmd");
            std::fs::write(
                &path,
                "@echo off\r\nif defined COTERM_TEST_SECRET_TOKEN (echo secret-leaked) else (echo claude 1.2.3)\r\n",
            )
            .unwrap();
            path
        };
        let detectors =
            ProviderDetector::with_cli_executables(BTreeMap::from([(CliName::Claude, claude)]));
        let result = detectors.run_command(CliName::Claude, &["--version"]).await;
        assert!(result.ok);
        assert_eq!(result.output, "claude 1.2.3");
    }

    #[test]
    fn profiles_and_detection_agy_probe_is_separate_from_gemini() {
        let cli = CliSet {
            agy: CommandResult {
                ok: true,
                output: "agy 0.4.0".to_owned(),
            },
            ..CliSet::default()
        };
        let agy = local_probe(
            &AgentOption::custom(
                "agy-gemini-neon",
                Some("gemini-4-neon-high".to_owned()),
                AgentHarness::Other,
                false,
            ),
            &cli,
        );
        assert_eq!(agy.state, ProviderProbeState::Online);
        assert_eq!(agy.version.as_deref(), Some("agy 0.4.0"));
        assert_eq!(agy.auth, None);
        let default_agy = local_probe(
            &AgentOption::custom("agy", None, AgentHarness::Other, false),
            &cli,
        );
        assert_eq!(default_agy.state, ProviderProbeState::Online);

        let gemini = local_probe(
            &AgentOption::custom("gemini", None, AgentHarness::Other, true),
            &cli,
        );
        assert_eq!(gemini.state, ProviderProbeState::Offline);
    }

    #[tokio::test]
    async fn profiles_and_detection_official_cli_is_independent_from_proxy_outage() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.fail_models.lock().unwrap() = true;
        let temp = TempDir::new().unwrap();
        #[cfg(unix)]
        let claude = {
            let path = temp.path().join("claude");
            std::fs::write(&path, "#!/bin/sh\nif [ \"$1\" = auth ]; then printf '%s' '{\"loggedIn\":true}'; else printf 'claude 1.2.3'; fi\n").unwrap();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            std::fs::set_permissions(&path, permissions).unwrap();
            path
        };
        #[cfg(windows)]
        let claude = {
            let path = temp.path().join("claude.cmd");
            std::fs::write(
                &path,
                "@echo off\r\nif \"%~1\"==\"auth\" (echo {\"loggedIn\":true}) else (echo claude 1.2.3)\r\n",
            )
            .unwrap();
            path
        };
        let mut executables = CliName::ALL
            .into_iter()
            .map(|name| (name, std::path::PathBuf::from(format!("/missing/{name:?}"))))
            .collect::<BTreeMap<_, _>>();
        executables.insert(CliName::Claude, claude);
        let detectors = ProviderDetector::with_cli_executables(executables);
        let mut input = bridge.input();
        input.options = Some(vec![AgentOption::custom(
            "claude-official",
            None,
            AgentHarness::Claude,
            false,
        )]);
        let official = detectors
            .detect_providers(input)
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(official.state, ProviderProbeState::Online);
        assert_eq!(official.source, ProviderProbeSource::Cli);
        assert_eq!(official.authenticated, Some(true));
        assert_eq!(official.version.as_deref(), Some("claude 1.2.3"));
        assert!(bridge.calls("/v1/messages").is_empty());
    }

    #[tokio::test]
    async fn profiles_and_detection_in_flight_ping_is_shared_by_concurrent_callers() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.reply.lock().unwrap() = Reply {
            status: 200,
            body: "{}",
            delay_ms: 100,
        };
        let detectors = Arc::new(detector_without_clis());
        let mut input = bridge.input();
        input.options = Some(vec![local("claude-shared", "shared-model")]);
        let (left, right) = tokio::join!(
            detectors.detect_providers(input.clone()),
            detectors.detect_providers(input),
        );
        left.unwrap();
        right.unwrap();
        assert_eq!(bridge.calls("/v1/messages:shared-model").len(), 1);
    }

    #[tokio::test]
    async fn profiles_and_detection_concurrent_completion_never_strands_waiters() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.reply.lock().unwrap() = Reply {
            status: 200,
            body: "{}",
            delay_ms: 1,
        };
        for _ in 0..40 {
            let detectors = Arc::new(detector_without_clis());
            let mut input = bridge.input();
            input.options = Some(vec![local("claude-shared", "shared-model")]);
            let waiters = (0..12)
                .map(|_| {
                    let detectors = Arc::clone(&detectors);
                    let input = input.clone();
                    tokio::spawn(async move { detectors.detect_providers(input).await.unwrap() })
                })
                .collect::<Vec<_>>();
            // Awaiting each handle is the per-waiter completion signal; the
            // timeout is only an outer bound so a genuinely stranded waiter
            // still fails instead of hanging. Generous enough for slow hosts.
            for waiter in waiters {
                tokio::time::timeout(Duration::from_secs(30), waiter)
                    .await
                    .expect("an in-flight provider waiter must observe completion")
                    .unwrap();
            }
        }
        assert_eq!(bridge.calls("/v1/messages:shared-model").len(), 40);
    }

    #[tokio::test]
    async fn profiles_and_detection_cancelled_owner_releases_in_flight_ownership() {
        let bridge = Bridge::start(&[]).await;
        *bridge.state.reply.lock().unwrap() = Reply {
            status: 200,
            body: "{}",
            delay_ms: 100,
        };
        let detectors = Arc::new(detector_without_clis());
        let mut input = bridge.input();
        input.options = Some(vec![local("claude-cancel", "cancel-model")]);
        let owner = {
            let detectors = Arc::clone(&detectors);
            let input = input.clone();
            tokio::spawn(async move { detectors.detect_providers(input).await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        owner.abort();
        let _ = owner.await;
        let result = tokio::time::timeout(
            Duration::from_millis(1_000),
            detectors.detect_providers(input),
        )
        .await
        .expect("a cancelled owner must not block retry")
        .unwrap();
        assert_eq!(result[0].state, ProviderProbeState::Online);
        assert!((1..=2).contains(&bridge.calls("/v1/messages:cancel-model").len()));
    }

    #[test]
    fn profiles_and_detection_classification_separates_observed_states() {
        assert_eq!(classify_ping(200, "", 0).state, ProviderProbeState::Online);
        assert_eq!(
            classify_ping(429, "", 0).state,
            ProviderProbeState::RateLimited
        );
        assert_eq!(
            classify_ping(400, "invalid model name", 0).state,
            ProviderProbeState::Offline
        );
        assert_eq!(
            classify_ping(503, "no healthy upstream", 0).state,
            ProviderProbeState::Offline
        );
        let unauthorized = classify_ping(401, "unauthorized", 42);
        assert_eq!(unauthorized.state, ProviderProbeState::Online);
        assert!(unauthorized.confirmed);
    }
}
