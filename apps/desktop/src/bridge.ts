import type { IslandSnapshot, JumpResult } from "./types";

export interface IslandTestMock {
  snapshot: IslandSnapshot;
  boundsLog?: Array<{ width: number; height: number; focusable: boolean; focus: boolean; ts: number }>;
  listeners?: Array<(snap: IslandSnapshot) => void>;
  emit?: (snap: IslandSnapshot) => void;
}

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
    __ISLAND_TEST_MOCK__?: IslandTestMock;
  }
}

export function isTauri(): boolean {
  return typeof window !== "undefined" && Boolean(window.__TAURI_INTERNALS__);
}

async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  return invoke<T>(cmd, args);
}

export async function subscribeSnapshot(
  onSnapshot: (snap: IslandSnapshot) => void
): Promise<() => void> {
  if (isTauri()) {
    const { listen } = await import("@tauri-apps/api/event");
    const unlisten = await listen<IslandSnapshot>("island:snapshot", (ev) => {
      onSnapshot(ev.payload);
    });
    const initial = await tauriInvoke<IslandSnapshot>("get_snapshot");
    onSnapshot(initial);
    return unlisten;
  }

  if (typeof window !== "undefined" && window.__ISLAND_TEST_MOCK__) {
    const mock = window.__ISLAND_TEST_MOCK__;
    mock.listeners = mock.listeners ?? [];
    mock.listeners.push(onSnapshot);
    mock.emit = (next: IslandSnapshot) => {
      mock.snapshot = next;
      for (const fn of mock.listeners ?? []) fn(next);
    };
    onSnapshot(mock.snapshot);
    return () => {
      mock.listeners = (mock.listeners ?? []).filter((fn) => fn !== onSnapshot);
    };
  }

  // Standalone browser dev fallback: connect to local daemon HTTP if running
  const fetchLocal = async () => {
    try {
      const res = await fetch("http://127.0.0.1:19876/state");
      if (res.ok) {
        onSnapshot((await res.json()) as IslandSnapshot);
      }
    } catch {
      // Offline preview state
      onSnapshot({
        daemon_ok: false,
        daemon_port: 19876,
        generated_at: new Date().toISOString(),
        prefs: { theme: "night", egg: false, shortcut: "Ctrl+Alt+Space" },
        projects: [],
        loose_todos: [],
        harness_colors: {},
      });
    }
  };
  await fetchLocal();
  const id = window.setInterval(fetchLocal, 2500);
  return () => window.clearInterval(id);
}

export async function subscribeGlobalToggle(onToggle: () => void): Promise<() => void> {
  if (!isTauri()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("island:toggle-expand", () => onToggle());
}

export async function subscribeWindowBlur(onBlur: () => void): Promise<() => void> {
  if (!isTauri()) return () => {};
  const { listen } = await import("@tauri-apps/api/event");
  return listen("island:blur", () => onBlur());
}

export const api = {
  setWindowBounds: async (width: number, height: number, focusable: boolean, focus = false) => {
    if (typeof window !== "undefined" && window.__ISLAND_TEST_MOCK__) {
      const mock = window.__ISLAND_TEST_MOCK__;
      mock.boundsLog = mock.boundsLog ?? [];
      mock.boundsLog.push({ width, height, focusable, focus, ts: performance.now() });
      return;
    }
    if (!isTauri()) return;
    await tauriInvoke("set_window_bounds", { width, height, focusable, focus });
  },
  reportFrontendDiag: async (diag: {
    view: string;
    shellWidth: number;
    shellHeight: number;
    shellLeft: number;
    shellTop: number;
    borderRadius: string;
    background: string;
    text: string;
    projectCount: number;
  }) => {
    if (!isTauri()) return;
    await tauriInvoke("report_frontend_diag", { diag }).catch(() => {});
  },
  markProjectSeen: async (projectId: string) => {
    if (!isTauri()) return;
    await tauriInvoke("mark_project_seen", { projectId });
  },
  clearAlert: async () => {
    if (!isTauri()) return;
    await tauriInvoke("clear_alert");
  },
  dismissJoin: async () => {
    if (!isTauri()) return;
    await tauriInvoke("dismiss_join");
  },
  retryDoctor: async (projectPath?: string | null) => {
    if (!isTauri()) return;
    await tauriInvoke("retry_doctor", { projectPath: projectPath ?? null });
  },
  jumpProject: async (projectId: string, sessionId?: string | null): Promise<JumpResult> => {
    if (isTauri()) {
      return tauriInvoke<JumpResult>("jump_project", {
        projectId,
        sessionId: sessionId ?? null,
      });
    }
    const res = await fetch(`http://127.0.0.1:19876/v1/jump/${encodeURIComponent(projectId)}`, {
      method: "POST",
    });
    return (await res.json()) as JumpResult;
  },
  addTodo: async (text: string, projectId: string | null) => {
    if (isTauri()) {
      await tauriInvoke("add_todo", { text, projectId });
      return;
    }
    await fetch("http://127.0.0.1:19876/v1/todos", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ text, project_id: projectId }),
    });
  },
  toggleTodo: async (id: string) => {
    if (isTauri()) {
      await tauriInvoke("toggle_todo", { id });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/todos/${encodeURIComponent(id)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ toggle: true }),
    });
  },
  moveTodo: async (id: string, projectId: string | null) => {
    if (isTauri()) {
      await tauriInvoke("move_todo", { id, projectId });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/todos/${encodeURIComponent(id)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ project_id: projectId }),
    });
  },
  deleteTodo: async (id: string) => {
    if (isTauri()) {
      await tauriInvoke("delete_todo", { id });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/todos/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
  },
  renameProject: async (projectId: string, name: string) => {
    if (isTauri()) {
      await tauriInvoke("rename_project", { projectId, name });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/projects/${encodeURIComponent(projectId)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ name }),
    });
  },
  recolorProject: async (projectId: string, color: string) => {
    if (isTauri()) {
      await tauriInvoke("recolor_project", { projectId, color });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/projects/${encodeURIComponent(projectId)}`, {
      method: "PATCH",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ color }),
    });
  },
  removeProject: async (projectId: string) => {
    if (isTauri()) {
      await tauriInvoke("remove_project", { projectId });
      return;
    }
    await fetch(`http://127.0.0.1:19876/v1/projects/${encodeURIComponent(projectId)}`, {
      method: "DELETE",
    });
  },
  toggleTheme: async () => {
    if (!isTauri()) return;
    await tauriInvoke("toggle_theme");
  },
  toggleEgg: async () => {
    if (!isTauri()) return;
    await tauriInvoke("toggle_egg");
  },
};
