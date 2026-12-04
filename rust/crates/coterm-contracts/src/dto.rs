//! Initial cross-crate DTOs mirrored from `src/shared/schema.ts`.
//!
//! IDs and timestamps stay strings here so storage and transport code preserve
//! their original values. Semantic validation belongs to the owning service.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectInput {
    pub name: String,
    pub workspace_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateConversationInput {
    pub project_id: String,
    pub name: String,
    #[serde(default = "default_provider")]
    pub provider: String,
}

fn default_provider() -> String {
    "claude-official".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    pub workspace_path: String,
    pub pinned: bool,
    pub order: i64,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchInput {
    pub query: String,
    pub limit: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GlobalSearchKind {
    Project,
    Conversation,
    Event,
    Terminal,
    Handoff,
    Artifact,
    Session,
}

impl GlobalSearchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Conversation => "conversation",
            Self::Event => "event",
            Self::Terminal => "terminal",
            Self::Handoff => "handoff",
            Self::Artifact => "artifact",
            Self::Session => "session",
        }
    }

    pub fn from_storage(value: &str) -> Option<Self> {
        match value {
            "project" => Some(Self::Project),
            "conversation" => Some(Self::Conversation),
            "event" => Some(Self::Event),
            "terminal" => Some(Self::Terminal),
            "handoff" => Some(Self::Handoff),
            "artifact" => Some(Self::Artifact),
            "session" => Some(Self::Session),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchResult {
    pub id: String,
    pub kind: GlobalSearchKind,
    pub title: String,
    pub snippet: String,
    pub project_id: Option<String>,
    pub conversation_id: Option<String>,
    pub terminal_id: Option<String>,
    pub native_session_id: Option<String>,
    pub project_name: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeModel {
    #[default]
    Default,
    Opus,
    Sonnet,
    Haiku,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSummary {
    pub brief: String,
    pub long_term_goal: String,
    pub recent_summary: String,
    pub updated_at: String,
    #[serde(default)]
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conversation {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub active_provider: String,
    pub primary_provider: String,
    pub claude_model: ClaudeModel,
    pub continued_from_conversation_id: Option<String>,
    pub handoff_source_conversation_id: Option<String>,
    pub archived: bool,
    pub summary: Option<ConversationSummary>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationFields {
    id: String,
    project_id: String,
    name: String,
    active_provider: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    primary_provider: Option<String>,
    #[serde(default)]
    claude_model: ClaudeModel,
    #[serde(default)]
    continued_from_conversation_id: Option<String>,
    #[serde(default)]
    handoff_source_conversation_id: Option<String>,
    archived: bool,
    #[serde(default)]
    summary: Option<ConversationSummary>,
    created_at: String,
    updated_at: String,
}

impl<'de> Deserialize<'de> for Conversation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let fields = ConversationFields::deserialize(deserializer)?;
        let primary_provider = fields
            .primary_provider
            .unwrap_or_else(|| fields.active_provider.clone());
        Ok(Self {
            id: fields.id,
            project_id: fields.project_id,
            name: fields.name,
            active_provider: fields.active_provider,
            primary_provider,
            claude_model: fields.claude_model,
            continued_from_conversation_id: fields.continued_from_conversation_id,
            handoff_source_conversation_id: fields.handoff_source_conversation_id,
            archived: fields.archived,
            summary: fields.summary,
            created_at: fields.created_at,
            updated_at: fields.updated_at,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSession {
    pub id: String,
    pub conversation_id: String,
    pub profile_id: String,
    pub native_session_id: Option<String>,
    pub status: ProviderSessionStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderSessionStatus {
    Idle,
    Running,
    Waiting,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectHistorySource {
    Coterm,
    ClaudeHistory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageInput {
    pub conversation_id: String,
    pub profile_id: String,
    pub text: String,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_workflow: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CouncilChairman {
    Auto,
    Qwen,
    #[default]
    Glm,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CouncilInput {
    pub conversation_id: String,
    pub question: String,
    #[serde(default)]
    pub chairman: CouncilChairman,
    #[serde(default)]
    pub execute_with: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CouncilStart {
    pub turn_group_id: String,
    pub turn_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalCommand {
    Status,
    Session,
    CompactStatus,
    Capabilities,
    Health,
    Handoff,
}

impl TerminalCommand {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Session => "session",
            Self::CompactStatus => "compact-status",
            Self::Capabilities => "capabilities",
            Self::Health => "health",
            Self::Handoff => "handoff",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCommandInput {
    pub conversation_id: String,
    pub command: TerminalCommand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffPacket {
    pub version: u8,
    pub generated_at: String,
    pub source_profile: String,
    pub target_profile: String,
    pub objective: String,
    pub facts: Vec<String>,
    pub decisions: Vec<String>,
    pub completed: Vec<String>,
    pub pending: Vec<String>,
    #[serde(default)]
    pub recent_terminal: Vec<String>,
    pub recent_messages: Vec<HandoffMessage>,
    pub attachments: Vec<HandoffAttachment>,
    pub constraints: Vec<String>,
    pub workspace: HandoffWorkspace,
    pub token_estimate: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffMessage {
    pub role: HandoffRole,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandoffRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffAttachment {
    pub name: String,
    pub mime_type: String,
    pub local_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffWorkspace {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub status: String,
    pub diff_stat: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenTotals {
    pub tokens_in: f64,
    pub tokens_out: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectHistorySession {
    pub source: ProjectHistorySource,
    pub provider_session_id: Option<String>,
    pub conversation_id: Option<String>,
    pub project_id: String,
    pub conversation_name: String,
    pub profile_id: String,
    pub native_session_id: Option<String>,
    pub history_key: Option<String>,
    pub size_bytes: Option<i64>,
    pub status: ProviderSessionStatus,
    pub summary: Option<ConversationSummary>,
    pub token_totals: Option<TokenTotals>,
    pub conversation_updated_at: String,
    pub session_updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub id: String,
    pub conversation_id: String,
    pub provider_session_id: Option<String>,
    pub turn_group_id: Option<String>,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub conversation_id: String,
    pub name: String,
    pub mime_type: String,
    pub local_path: String,
    pub size: i64,
    pub created_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventType {
    #[serde(rename = "user.message")]
    UserMessage,
    #[serde(rename = "assistant.progress")]
    AssistantProgress,
    #[serde(rename = "assistant.final")]
    AssistantFinal,
    #[serde(rename = "reasoning.summary")]
    ReasoningSummary,
    #[serde(rename = "plan.updated")]
    PlanUpdated,
    #[serde(rename = "tool.started")]
    ToolStarted,
    #[serde(rename = "tool.progress")]
    ToolProgress,
    #[serde(rename = "tool.completed")]
    ToolCompleted,
    #[serde(rename = "command.started")]
    CommandStarted,
    #[serde(rename = "command.output")]
    CommandOutput,
    #[serde(rename = "command.completed")]
    CommandCompleted,
    #[serde(rename = "file.changed")]
    FileChanged,
    #[serde(rename = "approval.requested")]
    ApprovalRequested,
    #[serde(rename = "approval.resolved")]
    ApprovalResolved,
    #[serde(rename = "user_input.requested")]
    UserInputRequested,
    #[serde(rename = "user_input.resolved")]
    UserInputResolved,
    #[serde(rename = "artifact.created")]
    ArtifactCreated,
    #[serde(rename = "agent.started")]
    AgentStarted,
    #[serde(rename = "agent.updated")]
    AgentUpdated,
    #[serde(rename = "agent.completed")]
    AgentCompleted,
    #[serde(rename = "council.started")]
    CouncilStarted,
    #[serde(rename = "council.member.started")]
    CouncilMemberStarted,
    #[serde(rename = "council.member.completed")]
    CouncilMemberCompleted,
    #[serde(rename = "council.review.completed")]
    CouncilReviewCompleted,
    #[serde(rename = "council.synthesis.started")]
    CouncilSynthesisStarted,
    #[serde(rename = "council.synthesis.completed")]
    CouncilSynthesisCompleted,
    #[serde(rename = "council.degraded")]
    CouncilDegraded,
    #[serde(rename = "council.cancelled")]
    CouncilCancelled,
    #[serde(rename = "warning")]
    Warning,
    #[serde(rename = "error")]
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedEvent {
    pub id: String,
    pub conversation_id: String,
    pub turn_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub provider_session_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub turn_group_id: Option<String>,
    #[serde(rename = "type")]
    pub event_type: EventType,
    pub created_at: String,
    pub sequence: u64,
    pub summary: String,
    pub payload: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApiSemanticSource {
    ProviderEvent,
    NativeTranscript,
    AgentDetector,
    ScreenFallback,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApiHarness {
    ClaudeCode,
    CodexCli,
    Powershell,
    Shell,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApiBackend {
    Anthropic,
    Openai,
    Qwen,
    Glm,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiAgentIdentity {
    pub harness: AgentApiHarness,
    pub backend: AgentApiBackend,
    pub model: Option<String>,
    pub profile: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiSemanticTaskState {
    pub summary: Option<String>,
    pub phase: Option<String>,
    pub source: Option<AgentApiSemanticSource>,
    pub confidence: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApiSemanticTurnStatus {
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiSemanticTurnState {
    pub status: Option<AgentApiSemanticTurnStatus>,
    pub summary: Option<String>,
    pub final_text: Option<String>,
    pub completed_at: Option<String>,
    pub source: Option<AgentApiSemanticSource>,
    pub confidence: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiPendingInteractionOption {
    pub id: String,
    pub label: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApiPendingInteractionType {
    Question,
    Choice,
    Approval,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiPendingInteraction {
    pub id: String,
    pub terminal_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<Option<String>>,
    #[serde(rename = "type")]
    pub interaction_type: AgentApiPendingInteractionType,
    pub prompt: String,
    pub options: Vec<AgentApiPendingInteractionOption>,
    pub source: AgentApiSemanticSource,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiSessionSemanticState {
    pub terminal_id: String,
    pub identity: AgentApiAgentIdentity,
    pub task: AgentApiSemanticTaskState,
    pub last_turn: AgentApiSemanticTurnState,
    pub pending_interaction: Option<AgentApiPendingInteraction>,
    pub updated_at: String,
}

// --- AgentApi voice turn routing --------------------------------------------
//
// Voice turns never carry raw audio across the wire; `text` is already
// egress-redacted by the main process before it is handed out.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApiVoiceTurnSource {
    Fast,
    Relay,
    Summary,
    Supervisor,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiVoiceTurnClarificationCandidate {
    pub terminal_id: String,
    pub title: String,
    pub project_label: String,
    pub display_state: AgentApiDisplayState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiVoiceTurnClarification {
    pub candidates: Vec<AgentApiVoiceTurnClarificationCandidate>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiVoiceTurnResult {
    pub epoch: u64,
    pub text: String,
    pub source: AgentApiVoiceTurnSource,
    pub spoken: bool,
    pub target_terminal_id: Option<String>,
    pub target_title: Option<String>,
    pub clarification: Option<AgentApiVoiceTurnClarification>,
}

// --- Persistent Live Voice --------------------------------------------------
// The logical session outlives a realtime room. Raw audio is intentionally
// absent from every persisted and transport-independent control DTO.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceSttLanguageMode {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "zh-TW")]
    ZhTw,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}

impl VoiceSttLanguageMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ZhTw => "zh-TW",
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceResponseLanguage {
    #[default]
    #[serde(rename = "zh-TW")]
    ZhTw,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "en-US")]
    EnUs,
}

impl VoiceResponseLanguage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ZhTw => "zh-TW",
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceSessionStatus {
    Starting,
    #[default]
    Listening,
    UserSpeaking,
    Thinking,
    Speaking,
    Muted,
    Reconnecting,
    Ended,
    Error,
}

impl VoiceSessionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Listening => "listening",
            Self::UserSpeaking => "user-speaking",
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
            Self::Muted => "muted",
            Self::Reconnecting => "reconnecting",
            Self::Ended => "ended",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceTurnRole {
    User,
    Agentapi,
    System,
}

impl VoiceTurnRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agentapi => "agentapi",
            Self::System => "system",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceTurnSource {
    Fast,
    Relay,
    Summary,
    Supervisor,
    Narration,
}

impl VoiceTurnSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Relay => "relay",
            Self::Summary => "summary",
            Self::Supervisor => "supervisor",
            Self::Narration => "narration",
        }
    }
}

impl From<AgentApiVoiceTurnSource> for VoiceTurnSource {
    fn from(source: AgentApiVoiceTurnSource) -> Self {
        match source {
            AgentApiVoiceTurnSource::Fast => Self::Fast,
            AgentApiVoiceTurnSource::Relay => Self::Relay,
            AgentApiVoiceTurnSource::Summary => Self::Summary,
            AgentApiVoiceTurnSource::Supervisor => Self::Supervisor,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSessionRecord {
    pub id: String,
    pub status: VoiceSessionStatus,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub last_active_at: String,
    pub rolling_summary: String,
    pub current_topic: Option<String>,
    pub active_terminal_id: Option<String>,
    pub transport: String,
    pub stt_language_mode: VoiceSttLanguageMode,
    pub response_language: VoiceResponseLanguage,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTurnRecord {
    pub id: String,
    pub voice_session_id: String,
    pub role: VoiceTurnRole,
    pub text: String,
    pub source: VoiceTurnSource,
    pub terminal_id: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceContextSnapshot {
    pub voice_session_id: String,
    pub rolling_summary: String,
    pub recent_turns: Vec<VoiceTurnRecord>,
    pub current_topic: Option<String>,
    pub active_terminal_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePipelineStageRecord {
    pub state: String,
    pub at_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames_per_second: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePipelineSnapshot {
    pub voice_session_id: String,
    pub updated_at_ms: f64,
    pub stages: BTreeMap<String, VoicePipelineStageRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveVoiceJoinInfo {
    pub url: String,
    pub token: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSessionCommandResult {
    pub session: VoiceSessionRecord,
    /// Missing except for `utterance`; that action emits an explicit null when
    /// the orchestrator has no reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<Option<AgentApiVoiceTurnResult>>,
    /// Missing when no realtime gateway exists; explicit null represents the
    /// chunked fallback when a gateway was attempted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<Option<LiveVoiceJoinInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_fallback_reason: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Option<VoicePipelineSnapshot>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellProfile {
    Powershell,
    Cmd,
    Wsl,
    Pwsh,
    Zsh,
    #[default]
    Bash,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalStatus {
    #[default]
    Running,
    Exited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalLabel {
    #[serde(default)]
    pub room: String,
    pub group: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageSource {
    Claude,
    Codex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UsageUnavailableReason {
    /// The official CLI has no usable login credentials on this computer.
    NotLoggedIn,
    /// Official credentials exist, but neither local files nor the provider
    /// have returned an account usage reading yet.
    NoUsageData,
    /// The official usage service could not be reached.
    NetworkUnavailable,
    /// The provider rejected the request or returned an unusable response.
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSlot {
    pub percent: Option<f64>,
    pub reset_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub source: UsageSource,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub claude5h: Option<UsageSlot>,
    pub claude7d: Option<UsageSlot>,
    pub codex7d: Option<UsageSlot>,
    pub fetched_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_unavailable_reason: Option<UsageUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_unavailable_reason: Option<UsageUnavailableReason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalContextUsage {
    pub used_tokens: u64,
    pub window_tokens: Option<u64>,
    pub percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DockTile {
    pub terminal_id: String,
    pub project_id: String,
    #[serde(default = "default_dock_tile_weight")]
    pub weight: f64,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub label: Option<TerminalLabel>,
}

fn default_dock_tile_weight() -> f64 {
    1.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DockLayout {
    pub tiles: Vec<DockTile>,
    pub selected_terminal_id: Option<String>,
    pub exclusive_terminal_id: Option<String>,
    pub rows: Vec<f64>,
    pub cols: Vec<Vec<f64>>,
    pub pty_cols: u16,
    pub pty_rows: u16,
}

impl Default for DockLayout {
    fn default() -> Self {
        Self {
            tiles: Vec::new(),
            selected_terminal_id: None,
            exclusive_terminal_id: None,
            rows: Vec::new(),
            cols: Vec::new(),
            pty_cols: 100,
            pty_rows: 28,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCreateInput {
    pub project_id: String,
    pub profile: ShellProfile,
    pub cwd: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub is_agent: bool,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_env: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<TerminalLabel>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInfo {
    pub id: String,
    pub project_id: String,
    pub profile: ShellProfile,
    pub title: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub status: TerminalStatus,
    pub started_at: String,
    pub closed_at: Option<String>,
    pub last_exit_code: Option<i32>,
    #[serde(default)]
    pub is_agent: bool,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub owned_by_agent_api: bool,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_summary_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_recap: Option<String>,
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub context_usage: Option<TerminalContextUsage>,
    #[serde(default)]
    pub label: Option<TerminalLabel>,
    #[serde(default)]
    pub agent_handle: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSnapshot {
    pub info: TerminalInfo,
    pub scrollback: String,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffRequest {
    pub target_profile: String,
    pub objective: String,
    pub idempotency_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalHandoffSource {
    NativeTranscript,
    SanitizedScrollback,
    ScreenSnapshot,
    Mixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalHandoffSummarizerProfile {
    ClaudeLocalMain,
    ClaudeLocalLong,
    Deterministic,
}

impl TerminalHandoffSummarizerProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeLocalMain => "claude-local-main",
            Self::ClaudeLocalLong => "claude-local-long",
            Self::Deterministic => "deterministic",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffWorktree {
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub head: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub diff_stat: Option<String>,
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffState {
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub canonical: Option<PtyState>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub authoritative_source: Option<PtyStateSource>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub matched_rule_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffLastCommand {
    pub command: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub exit_code: Option<i32>,
    pub ended_at: String,
}

/// Versioned PTY-to-PTY packet. Raw terminal text and live terminal/project IDs
/// never appear in this structure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffPacket {
    pub version: u8,
    pub source_session_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub source_profile: Option<String>,
    pub target_profile: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub project_id: Option<String>,
    pub worktree: TerminalHandoffWorktree,
    pub brief: String,
    pub completed: Vec<String>,
    pub changed_files: Vec<String>,
    pub verification: Vec<String>,
    pub pending: Vec<String>,
    pub next_action: String,
    pub risks: Vec<String>,
    pub state: TerminalHandoffState,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub last_command: Option<TerminalHandoffLastCommand>,
    pub source: TerminalHandoffSource,
    pub partial: bool,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffProvenance {
    pub source: TerminalHandoffSource,
    pub summarizer_profile: TerminalHandoffSummarizerProfile,
    pub input_bytes: u64,
    pub packet_bytes: u64,
    pub token_estimate: u64,
    pub ledger_id: String,
    pub created_at: String,
    pub reused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalHandoffResult {
    pub packet: TerminalHandoffPacket,
    pub formatted_prompt: String,
    pub provenance: TerminalHandoffProvenance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyState {
    Starting,
    Running,
    WaitingInput,
    ApprovalRequired,
    Blocked,
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PtyStateSource {
    Heuristic,
    Screen,
    Jev,
    Osc,
    Broker,
    Provider,
    Process,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApiDisplayState {
    Starting,
    Running,
    WaitingInput,
    Approval,
    Blocked,
    Error,
    Done,
    Idle,
    Exited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApiLifecycleStatus {
    Running,
    Exited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApiScrollbackMode {
    Normal,
    AlternateScreen,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiSessionWorldState {
    pub terminal_id: String,
    pub project_id: String,
    pub display_name: String,
    pub project_label: String,
    pub agent_profile: Option<String>,
    pub canonical_state: PtyState,
    pub lifecycle_status: AgentApiLifecycleStatus,
    pub display_state: AgentApiDisplayState,
    pub source: PtyStateSource,
    pub attention_notification_id: Option<String>,
    pub last_transition_at: String,
    pub age_ms: f64,
    pub selected: bool,
    pub scrollback_mode: Option<AgentApiScrollbackMode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PtyStateChangedPayload {
    pub terminal_id: String,
    pub project_id: String,
    pub state: PtyState,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub previous_state: Option<PtyState>,
    pub source: PtyStateSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalDataPayload {
    pub terminal_id: String,
    pub project_id: String,
    pub data: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<bool>,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeStatus {
    #[default]
    Active,
    Merged,
    Aborted,
    Conflict,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorktreePermissionsPreset {
    #[default]
    Ask,
    Trusted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub id: String,
    pub project_id: String,
    pub branch: String,
    pub worktree_path: String,
    pub base_ref: String,
    pub status: WorktreeStatus,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub resume_command: Option<String>,
    #[serde(default)]
    pub pr_url: Option<String>,
    #[serde(default)]
    pub permissions_preset: WorktreePermissionsPreset,
    /// Runtime-only terminal occupancy; never persisted in SQLite.
    #[serde(default)]
    pub has_running_terminal: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeDiffSummary {
    pub worktree_id: String,
    pub branch: String,
    pub base_ref: String,
    pub diff_stat: String,
    pub commits: String,
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeCreateInput {
    pub project_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions_preset: Option<WorktreePermissionsPreset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeListInput {
    pub project_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeIdInput {
    pub worktree_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeMergeInput {
    pub worktree_id: String,
    pub confirm: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeBindSessionInput {
    pub worktree_id: String,
    pub terminal_id: String,
    pub native_session_id: String,
    pub agent_profile: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorktreeResumeInput {
    pub worktree_id: String,
    pub terminal_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointPhase {
    #[default]
    Pre,
    Post,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckpointKind {
    WorktreeCommit,
    GitStash,
    FileSnapshot,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointStatus {
    #[default]
    Active,
    Failed,
    Restored,
    Superseded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub turn_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub conversation_id: Option<String>,
    pub project_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub worktree_id: Option<String>,
    pub phase: CheckpointPhase,
    pub kind: CheckpointKind,
    pub status: CheckpointStatus,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    #[serde(default)]
    pub snapshot_path: Option<String>,
    #[serde(default)]
    pub workspace_fingerprint: Option<String>,
    #[serde(default)]
    pub file_count: u64,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub partial: bool,
    pub created_at: String,
    #[serde(default)]
    pub finalized_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointFileChange {
    pub path: String,
    pub status: CheckpointFileStatus,
    #[serde(default)]
    pub old_path: Option<String>,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub oversize: bool,
    #[serde(default)]
    pub diff: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointDiffBase {
    Pre,
    Working,
    Ref,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointDiff {
    pub checkpoint_id: String,
    pub base: CheckpointDiffBase,
    pub stat: String,
    pub files: Vec<CheckpointFileChange>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointListInput {
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_non_null")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointIdInput {
    pub checkpoint_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointDiffInputBase {
    Pre,
    #[default]
    Working,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointDiffInput {
    pub checkpoint_id: String,
    #[serde(default)]
    pub base: CheckpointDiffInputBase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointRestorePreviewInput {
    pub checkpoint_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointRestorePreview {
    pub checkpoint_id: String,
    pub preview_token: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub workspace_fingerprint: Option<String>,
    pub affected_files: Vec<String>,
    pub drift_detected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointRestoreInput {
    pub checkpoint_id: String,
    pub confirm: bool,
    pub preview_token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointHunkRestoreInput {
    pub checkpoint_id: String,
    pub file_path: String,
    pub hunk_index: u64,
    pub confirm: bool,
    pub preview_token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckpointRestoreStatus {
    Applied,
    Refused,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointRestoreRecord {
    pub id: String,
    pub checkpoint_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub turn_id: Option<String>,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub conversation_id: Option<String>,
    pub project_id: String,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub worktree_id: Option<String>,
    pub status: CheckpointRestoreStatus,
    #[serde(default)]
    pub reason: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointUndoInput {
    pub conversation_id: String,
    pub confirm: bool,
    pub preview_token: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckpointCreateExplicitInput {
    pub project_id: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub phase: CheckpointPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApiWorkflowState {
    Queued,
    DispatchingImplementation,
    WaitingImplementation,
    BuildingReviewPacket,
    DispatchingReview,
    WaitingReview,
    ChangesRequested,
    ReadyForHumanReview,
    NeedsHuman,
    Blocked,
    Failed,
    Canceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApiStepKind {
    ImplementationDispatch,
    ImplementationWait,
    Handoff,
    ReviewDispatch,
    ReviewWait,
    CorrectionDispatch,
    CorrectionRunningWait,
    CorrectionDoneWait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApiStepStatus {
    Pending,
    Dispatching,
    Waiting,
    Completed,
    NeedsHuman,
    Failed,
    Canceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApiReviewVerdict {
    Approved,
    ChangesRequested,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentApiReviewSeverity {
    Critical,
    Major,
    Minor,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentApiReviewFinding {
    pub severity: AgentApiReviewSeverity,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub file: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_positive_integer",
        skip_serializing_if = "Option::is_none"
    )]
    pub line: Option<i64>,
    pub message: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub suggested_fix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentApiReviewResult {
    pub verdict: AgentApiReviewVerdict,
    pub summary: String,
    pub findings: Vec<AgentApiReviewFinding>,
    pub verification: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentApiWorkflowOutcome {
    pub code: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<AgentApiReviewResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentApiWorkflowCreate {
    pub project_id: String,
    pub task: String,
    pub idempotency_key: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub branch: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_non_null",
        skip_serializing_if = "Option::is_none"
    )]
    pub base_ref: Option<String>,
    #[serde(default = "default_agentapi_implementer")]
    pub implementer: String,
    #[serde(default = "default_agentapi_reviewer")]
    pub reviewer: String,
}

fn default_agentapi_implementer() -> String {
    "claude-local-main".to_owned()
}

fn default_agentapi_reviewer() -> String {
    "codex-local-main".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiWorkflow {
    pub id: String,
    pub project_id: String,
    pub task: String,
    pub idempotency_key: String,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub implementer: String,
    pub reviewer: String,
    pub state: AgentApiWorkflowState,
    pub resume_state: Option<AgentApiWorkflowState>,
    pub review_loop: i64,
    pub worktree_id: Option<String>,
    pub worktree_path: Option<String>,
    pub terminal_id: Option<String>,
    pub session_id: Option<String>,
    pub handoff_id: Option<String>,
    pub last_outcome: Option<AgentApiWorkflowOutcome>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiWorkflowStep {
    pub id: String,
    pub workflow_id: String,
    pub kind: AgentApiStepKind,
    pub attempt: i64,
    pub idempotency_key: String,
    pub status: AgentApiStepStatus,
    pub terminal_id: Option<String>,
    pub session_id: Option<String>,
    pub handoff_id: Option<String>,
    pub outcome: Option<AgentApiWorkflowOutcome>,
    pub revision: i64,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

/// Optional non-nullable fields may be absent but may not contain JSON null.
fn deserialize_optional_non_null<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Match z.number().int().positive(): JSON 1 and 1.0 are equivalent,
/// null is not an omitted optional, and unsafe integers are rejected.
fn deserialize_optional_positive_integer<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let number = serde_json::Number::deserialize(deserializer)?;
    if let Some(value) = number.as_i64()
        && value > 0
    {
        return Ok(Some(value));
    }
    if let Some(value) = number.as_f64()
        && value.is_finite()
        && value > 0.0
        && value.fract() == 0.0
        && value <= 9_007_199_254_740_991.0
    {
        return Ok(Some(value as i64));
    }
    Err(<D::Error as serde::de::Error>::custom(
        "expected a positive safe integer",
    ))
}

/// Optional nullable fields preserve absent versus explicit JSON null.
fn deserialize_optional_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Required nullable fields must be present and may contain JSON null.
fn deserialize_required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
