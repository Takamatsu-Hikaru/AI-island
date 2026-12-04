use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const PROJECT_COLORS: &[&str] = &[
    "#FF375F", "#FF9F0A", "#FFD60A", "#30D158", "#64D2FF", "#5E5CE6", "#BF5AF2",
];

pub const FALLBACK_HARNESS_COLORS: &[&str] = &["#E5A8D8", "#C9D96B", "#F2C98A", "#8AD4D8"];

pub fn known_harness_color(harness: &str) -> Option<&'static str> {
    match harness.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Some("#E8906B"),
        "codex" | "openai-codex" => Some("#7FA7E0"),
        "deepseek" | "deepseek-harness" | "dsh" => Some("#5CC3A0"),
        "antigravity" | "agy" => Some("#B4A7F5"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMode {
    /// Actively working (tool calls / edits / running commands) -> bouncing blob
    Hop,
    /// Reasoning / reading / planning -> eyes looking left-right
    Think,
    /// Waiting for human input / approval / answer -> bobbing + "!" bubble
    Wait,
    /// Task completed -> eyes closed + "z"
    Sleep,
    /// State stale or ambiguous -> never lie as working
    Uncertain,
    /// Process gone or hook disconnected -> explicitly surfaced
    Disconnected,
}

impl AgentMode {
    pub fn is_active(self) -> bool {
        matches!(self, AgentMode::Hop | AgentMode::Think)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    WindowsTerminal,
    VsCode,
    CodexDesktop,
    Herdr,
    Orca,
    Antigravity,
    ConHost,
    Wsl,
    #[default]
    Unknown,
}

impl TerminalKind {
    pub fn display_label(&self) -> &'static str {
        match self {
            TerminalKind::WindowsTerminal => "Windows Terminal",
            TerminalKind::VsCode => "VS Code",
            TerminalKind::CodexDesktop => "Codex",
            TerminalKind::Herdr => "herdr",
            TerminalKind::Orca => "Orca",
            TerminalKind::Antigravity => "Antigravity",
            TerminalKind::ConHost => "终端",
            TerminalKind::Wsl => "WSL",
            TerminalKind::Unknown => "终端",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TerminalTarget {
    #[serde(default)]
    pub kind: TerminalKind,
    #[serde(default)]
    pub hwnd: Option<isize>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub wt_session: Option<String>,
    #[serde(default)]
    pub tab_title: Option<String>,
    #[serde(default)]
    pub pane_id: Option<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub resume_cmd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrajEntry {
    pub at: DateTime<Utc>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgent {
    pub id: String,
    pub harness: String,
    pub mode: AgentMode,
    pub label: String,
    pub updated_at: DateTime<Utc>,
}

pub const TITLE_PRIORITY_BIND: u8 = 50;
pub const TITLE_PRIORITY_CLAUDE_CUSTOM: u8 = 40;
pub const TITLE_PRIORITY_CLAUDE_AI: u8 = 30;
pub const TITLE_PRIORITY_SESSION_TITLE: u8 = 25;
pub const TITLE_PRIORITY_FIRST_PROMPT: u8 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    pub project_id: String,
    pub harness: String,
    pub mode: AgentMode,
    pub short: String,
    pub label: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub title_priority: u8,
    #[serde(default)]
    pub last_message: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub traj: Vec<TrajEntry>,
    #[serde(default)]
    pub subs: Vec<SubAgent>,
    #[serde(default)]
    pub terminal: TerminalTarget,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub leaving: bool,
    #[serde(default)]
    pub gone: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub last_hook_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub remote_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBinding {
    pub harness: String,
    pub session_id: String,
    pub project_id: String,
    #[serde(default)]
    pub title: String,
    pub bound_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindSessionRequest {
    pub project: String,
    pub session_id: String,
    pub harness: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindSessionResult {
    pub binding: SessionBinding,
    pub project: Project,
    pub project_created: bool,
    pub promoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnbindSessionRequest {
    pub session_id: String,
    #[serde(default)]
    pub harness: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSessionTitleRequest {
    pub session_id: String,
    #[serde(default)]
    pub harness: Option<String>,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub harness: String,
    pub session_id: String,
    pub title: String,
    #[serde(default)]
    pub cwd: Option<String>,
    pub mode: AgentMode,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub gone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub desc: String,
    pub color: String,
    pub path: String,
    #[serde(default)]
    pub wsl_path: Option<String>,
    pub registered_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub text: String,
    pub done: bool,
    #[serde(default)]
    pub done_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Night,
    Day,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub theme: ThemeMode,
    #[serde(default)]
    pub egg: bool,
    #[serde(default = "default_shortcut")]
    pub shortcut: String,
}

fn default_shortcut() -> String {
    "Ctrl+Alt+Space".to_string()
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Night,
            egg: false,
            shortcut: default_shortcut(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinPhase {
    Joining,
    Joined,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinBanner {
    pub project_id: String,
    pub name: String,
    #[serde(default)]
    pub desc: String,
    pub color: String,
    pub creature: String,
    pub phase: JoinPhase,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub project_path: Option<String>,
    #[serde(default)]
    pub config_path: Option<String>,
    #[serde(default)]
    pub doctor_step: Option<u8>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertBanner {
    pub project_id: String,
    pub session_id: String,
    pub triggered_at: DateTime<Utc>,
}

/// Universal inbound event pushed by hooks, CLI, file watchers, or third-party adapters (herdr/Orca/remote).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionEvent {
    #[serde(default)]
    pub session_id: String,
    /// Optional explicit project_id; if absent, `cwd` is matched against registered projects.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Working directory of the agent session (Windows or WSL path).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Harness identifier: claude, codex, deepseek, antigravity, herdr, orca, opencode, etc.
    pub harness: String,
    pub mode: AgentMode,
    /// Ultra-short status (<= 14 chars) for expanded card chips.
    #[serde(default)]
    pub short: Option<String>,
    /// One-sentence human-readable summary for detail card & "call you" banner.
    #[serde(default)]
    pub label: Option<String>,
    /// Optional trajectory entry appended if non-empty.
    #[serde(default)]
    pub traj_text: Option<String>,
    /// If set, this event describes a child subagent under `parent_session_id`.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// When true on a subagent event, removes/finishes that subagent.
    #[serde(default)]
    pub subagent_done: bool,
    /// Terminal / window metadata for accurate "前往" jump.
    #[serde(default)]
    pub terminal: Option<TerminalTarget>,
    /// Origin adapter / transport label ("hook", "watcher", "cli", "herdr", "orca", "remote").
    #[serde(default)]
    pub source: Option<String>,
    /// Optional remote host label for SSH-forwarded agents.
    #[serde(default)]
    pub remote_host: Option<String>,
    /// Optional conversation title discovered from harness metadata (custom-title / ai-title / session title / first prompt).
    #[serde(default)]
    pub title_hint: Option<String>,
    /// Precedence for `title_hint` (higher wins: bind/report=50 > custom-title=40 > ai-title=30 > session=25 > first_prompt=10).
    #[serde(default)]
    pub title_priority: u8,
    /// Optional last assistant response ("停在哪") captured at turn end.
    #[serde(default)]
    pub last_message: Option<String>,
    /// When true, updates metadata (title / last_message / cwd) without modifying session mode or trajectory.
    #[serde(default)]
    pub metadata_only: bool,
    /// When true, this event comes from a non-interactive executor (e.g., `codex exec` dispatched by another agent)
    /// and must stay hidden unless nested under its dispatching parent session or explicitly bound via `island bind`.
    #[serde(default)]
    pub is_executor: bool,
    #[serde(default = "Utc::now")]
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterProjectRequest {
    pub path: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectView {
    pub id: String,
    pub name: String,
    pub desc: String,
    pub color: String,
    pub path: String,
    pub display_path: String,
    pub score: u8,
    pub note: String,
    pub elapsed: String,
    pub agents: Vec<AgentView>,
    pub todos: Vec<TodoItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrajView {
    pub t: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentView {
    pub id: String,
    pub harness: String,
    pub color: String,
    pub mode: AgentMode,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentView {
    pub id: String,
    pub key: String,
    pub harness: String,
    pub color: String,
    pub mode: AgentMode,
    pub short: String,
    pub label: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub last_message: Option<String>,
    pub leaving: bool,
    pub traj: Vec<TrajView>,
    pub subs: Vec<SubAgentView>,
    pub terminal: TerminalTarget,
    pub source: String,
    pub remote_host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IslandSnapshot {
    pub daemon_ok: bool,
    pub daemon_port: u16,
    pub generated_at: DateTime<Utc>,
    pub prefs: Prefs,
    pub projects: Vec<ProjectView>,
    pub loose_todos: Vec<TodoItem>,
    pub alert: Option<AlertBanner>,
    pub join: Option<JoinBanner>,
    pub fresh_project_id: Option<String>,
    pub harness_colors: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpResult {
    pub ok: bool,
    pub used_fallback: bool,
    pub target_label: String,
    pub message: String,
    pub target_rect: Option<[i32; 4]>,
}
