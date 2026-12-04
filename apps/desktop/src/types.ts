export type AgentMode =
  | "hop"
  | "think"
  | "wait"
  | "sleep"
  | "uncertain"
  | "disconnected";

export type ThemeMode = "night" | "day";
export type JoinPhase = "joining" | "joined" | "failed";

export interface TerminalTarget {
  kind: string;
  hwnd?: number | null;
  pid?: number | null;
  wt_session?: string | null;
  tab_title?: string | null;
  pane_id?: string | null;
  cwd?: string | null;
  resume_cmd?: string | null;
}

export interface TrajView {
  t: string;
  text: string;
}

export interface SubAgentView {
  id: string;
  harness: string;
  color: string;
  mode: AgentMode;
  label: string;
}

export interface AgentView {
  id: string;
  key: string;
  harness: string;
  color: string;
  mode: AgentMode;
  short: string;
  label: string;
  title?: string | null;
  last_message?: string | null;
  leaving: boolean;
  traj: TrajView[];
  subs: SubAgentView[];
  terminal: TerminalTarget;
  source: string;
  remote_host?: string | null;
}

export interface TodoItem {
  id: string;
  text: string;
  done: boolean;
  done_at?: string | null;
  project_id?: string | null;
  created_at: string;
}

export interface ProjectView {
  id: string;
  name: string;
  desc: string;
  color: string;
  path: string;
  display_path: string;
  score: number; // 0 wait, 1 active/uncertain/disconnected, 2 done, 3 idle
  note: string;
  elapsed: string;
  agents: AgentView[];
  todos: TodoItem[];
}

export interface Prefs {
  theme: ThemeMode;
  egg: boolean;
  shortcut: string;
}

export interface AlertBanner {
  project_id: string;
  session_id: string;
  triggered_at: string;
}

export interface JoinBanner {
  project_id: string;
  name: string;
  desc: string;
  color: string;
  creature: string;
  phase: JoinPhase;
  reason?: string | null;
  project_path?: string | null;
  config_path?: string | null;
  doctor_step?: number | null;
  updated_at: string;
}

export interface IslandSnapshot {
  daemon_ok: boolean;
  daemon_port: number;
  generated_at: string;
  prefs: Prefs;
  projects: ProjectView[];
  loose_todos: TodoItem[];
  alert?: AlertBanner | null;
  join?: JoinBanner | null;
  fresh_project_id?: string | null;
  harness_colors: Record<string, string>;
}

export interface JumpResult {
  ok: boolean;
  used_fallback: boolean;
  target_label: string;
  message: string;
  target_rect?: [number, number, number, number] | null;
}
