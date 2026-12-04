import type { AgentView, ProjectView } from "./types";

export type ViewMode = "compact" | "expanded" | "detail";

export interface WindowSyncSnapshot {
  view: ViewMode;
  shellW: number;
  shellH: number;
  hasMenu: boolean;
}

export interface ShrinkPlan {
  defer: boolean;
  waitProps: Array<"width" | "height">;
}

/**
 * Deterministic 0..4 Easter-egg accessory index keyed strictly by session ID,
 * ensuring the exact same accessory appears in expanded cards, detail view,
 * and the call-you alert banner regardless of backend re-sorting.
 */
export function accessoryIndexForSession(sessionId: string): number {
  let hash = 2166136261; // FNV-1a 32-bit offset basis
  for (let i = 0; i < sessionId.length; i++) {
    hash ^= sessionId.charCodeAt(i);
    hash = Math.imul(hash, 16777619);
  }
  return (hash >>> 0) % 5;
}

/**
 * Resolve which agent trajectory is expanded inside a project detail view,
 * keyed by stable session ID (`agent.id`) rather than array index.
 *
 * - `explicit === null`: user explicitly collapsed all trajectories.
 * - `typeof explicit === "string"`: keep that agent open if still present.
 * - otherwise: default to first waiting agent, else first non-sleeping agent, else first agent.
 */
export function resolveOpenAgentId(
  project: ProjectView,
  explicit: string | null | undefined
): string | null {
  if (explicit === null) return null;
  if (typeof explicit === "string" && project.agents.some((a) => a.id === explicit)) {
    return explicit;
  }
  const waiting = project.agents.find((a) => a.mode === "wait");
  if (waiting) return waiting.id;
  const active = project.agents.find((a) => a.mode !== "sleep");
  if (active) return active.id;
  return project.agents[0]?.id ?? null;
}

/**
 * Step detail-view open agent up/down using stable session IDs.
 */
export function stepAgentSelection(
  agents: AgentView[],
  currentId: string | null,
  dir: 1 | -1
): string | null {
  const n = agents.length;
  if (n === 0) return null;
  const curIdx = currentId ? agents.findIndex((a) => a.id === currentId) : -1;
  const start = curIdx < 0 ? (dir === 1 ? -1 : n) : curIdx;
  const nextIdx = Math.max(0, Math.min(n - 1, start + dir));
  return agents[nextIdx]?.id ?? null;
}

/**
 * Keep keyboard-highlighted project locked to the same project ID across backend re-sorts.
 */
export function resolveSelectedProjectId(
  projects: ProjectView[],
  currentId: string | null
): string | null {
  if (projects.length === 0) return null;
  if (currentId && projects.some((p) => p.id === currentId)) {
    return currentId;
  }
  return projects[0].id;
}

/**
 * Step expanded-view keyboard highlight up/down using stable project IDs.
 */
export function stepProjectSelection(
  projects: ProjectView[],
  currentId: string | null,
  kbdActive: boolean,
  dir: 1 | -1
): string | null {
  const n = projects.length;
  if (n === 0) return null;
  const curIdx =
    kbdActive && currentId ? projects.findIndex((p) => p.id === currentId) : -1;
  const start = curIdx < 0 ? (dir === 1 ? -1 : n) : curIdx;
  const nextIdx = Math.max(0, Math.min(n - 1, start + dir));
  return projects[nextIdx]?.id ?? null;
}

/**
 * Format doctor failure metadata strictly from real backend fields.
 * Never falls back to demo placeholder strings like "~/.codex/config.toml" or "第 2 步".
 */
export function formatDoctorFailureMeta(
  configPath?: string | null,
  doctorStep?: number | null
): string | null {
  const parts: string[] = [];
  const trimmedPath = configPath?.trim();
  if (trimmedPath) {
    parts.push(trimmedPath);
  }
  if (typeof doctorStep === "number" && Number.isFinite(doctorStep) && doctorStep > 0) {
    parts.push(`island doctor 第 ${doctorStep} 步`);
  }
  return parts.length > 0 ? parts.join(" · ") : null;
}

/**
 * Decide whether shrinking the native Win32 window should wait for CSS `transitionend`
 * on `.island-shell`, or shrink immediately.
 *
 * - Closing a context menu while already in compact view does NOT animate `.island-shell`,
 *   so we MUST shrink immediately so transparent window pixels never block clicks underneath.
 * - Collapsing from expanded/detail (or compact alert) to compact capsule DOES animate
 *   `.island-shell` width/height, so we defer until `transitionend` (with a safety fallback).
 */
export function shouldDeferWindowShrink(
  prev: WindowSyncSnapshot,
  next: WindowSyncSnapshot
): ShrinkPlan {
  if (next.view !== "compact" || next.hasMenu) {
    return { defer: false, waitProps: [] };
  }
  const waitProps: Array<"width" | "height"> = [];
  if (next.shellW < prev.shellW) waitProps.push("width");
  if (next.shellH < prev.shellH) waitProps.push("height");
  return {
    defer: waitProps.length > 0,
    waitProps,
  };
}

/**
 * Expanded project card row text: prefer conversation title; fall back to status short phrase.
 * Never displays `last_message` (which belongs strictly in the detail card).
 */
export function expandedAgentRowText(agent: Pick<AgentView, "title" | "short">): string {
  const title = agent.title?.trim();
  return title ? title : agent.short;
}

/**
 * Clamp DOM-measured expanded/detail height (content height + 36px top bar) to [220, 640].
 */
export function clampExpandedHeight(contentHeight: number, headerHeight = 36): number {
  if (!Number.isFinite(contentHeight) || contentHeight <= 0) {
    return 220;
  }
  return Math.min(Math.max(Math.ceil(contentHeight) + headerHeight, 220), 640);
}
