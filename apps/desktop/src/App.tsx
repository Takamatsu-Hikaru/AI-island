import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { api, subscribeGlobalToggle, subscribeSnapshot, subscribeWindowBlur } from "./bridge";
import {
  accessoryIndexForSession,
  clampExpandedHeight,
  expandedAgentRowText,
  formatDoctorFailureMeta,
  resolveOpenAgentId,
  resolveSelectedProjectId,
  shouldDeferWindowShrink,
  stepAgentSelection,
  stepProjectSelection,
  type ViewMode,
  type WindowSyncSnapshot,
} from "./islandLogic";
import type { AgentMode, IslandSnapshot, ProjectView, TodoItem } from "./types";

const SINGLE_LINE: React.CSSProperties = {
  whiteSpace: "nowrap",
  overflow: "hidden",
  textOverflow: "ellipsis",
  minWidth: 0,
};

interface JumpBannerState {
  pid: string;
  ok: boolean;
  usedFallback: boolean;
  name: string;
  color: string;
  target: string;
}

interface ContextMenuState {
  kind: "project" | "island";
  pid?: string;
  x: number;
  y: number;
  renaming: boolean;
}

const PROJECT_COLORS = [
  "#FF375F",
  "#FF9F0A",
  "#FFD60A",
  "#30D158",
  "#64D2FF",
  "#5E5CE6",
  "#BF5AF2",
];

const EMPTY_SNAPSHOT: IslandSnapshot = {
  daemon_ok: true,
  daemon_port: 19876,
  generated_at: "",
  prefs: { theme: "night", egg: false, shortcut: "Ctrl+Alt+Space" },
  projects: [],
  loose_todos: [],
  harness_colors: {},
};

function blobClass(mode: AgentMode, small: boolean, egg: boolean, idx?: number): string {
  const base = `blob ${small ? "sm " : ""}${mode}`;
  if (egg && !small && idx !== undefined) {
    return `${base} egg a${idx % 5}`;
  }
  return base;
}

export function App() {
  const [snap, setSnap] = useState<IslandSnapshot>(EMPTY_SNAPSHOT);
  const [view, setView] = useState<ViewMode>("compact");
  const [selId, setSelId] = useState<string>("");
  const [openAgentId, setOpenAgentId] = useState<Record<string, string | null>>({});
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [looseTarget, setLooseTarget] = useState<string | null>(null);
  const [draggingId, setDraggingId] = useState<string | null>(null);
  const [dragOverKey, setDragOverKey] = useState<string | null>(null);
  const [kbd, setKbd] = useState(false);
  const [hiProjectId, setHiProjectId] = useState<string | null>(null);
  const [measuredH, setMeasuredH] = useState<number>(252);
  const [copied, setCopied] = useState(false);
  const [party, setParty] = useState(false);
  const [jump, setJump] = useState<JumpBannerState | null>(null);
  const [menu, setMenu] = useState<ContextMenuState | null>(null);
  const [renameText, setRenameText] = useState("");
  const [localTheme, setLocalTheme] = useState<"night" | "day" | null>(null);
  const [localEgg, setLocalEgg] = useState<boolean | null>(null);
  const [alertVisibleKey, setAlertVisibleKey] = useState<string | null>(null);
  const [failTheater, setFailTheater] = useState(false);

  const rootRef = useRef<HTMLDivElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const contentRef = useRef<HTMLDivElement | null>(null);
  const viewRef = useRef<ViewMode>("compact");
  const selIdRef = useRef<string>("");
  const projectsRef = useRef<ProjectView[]>([]);
  const clickTimesRef = useRef<number[]>([]);
  const dragScrollRef = useRef<{
    el: HTMLDivElement;
    y: number;
    top: number;
    moved: boolean;
    id: number;
  } | null>(null);
  const justDraggedRef = useRef(false);
  const lastAlertKeyRef = useRef<string | null>(null);
  const lastFailKeyRef = useRef<string | null>(null);
  const prevSyncRef = useRef<WindowSyncSnapshot>({
    view: "compact",
    shellW: 370,
    shellH: 34,
    hasMenu: false,
  });

  viewRef.current = view;
  selIdRef.current = selId;
  projectsRef.current = snap.projects;

  useEffect(() => {
    let unsubSnap: (() => void) | undefined;
    let unsubToggle: (() => void) | undefined;
    let unsubBlur: (() => void) | undefined;

    subscribeSnapshot((next) => {
      setSnap(next);
      // Reconcile optimistic theme/egg overrides once backend prefs match
      setLocalTheme((cur) => (cur === next.prefs.theme ? null : cur));
      setLocalEgg((cur) => (cur === next.prefs.egg ? null : cur));
    }).then((fn) => {
      unsubSnap = fn;
    });

    const collapseNow = () => {
      if (viewRef.current === "detail") {
        const curSel =
          projectsRef.current.find((x) => x.id === selIdRef.current) ?? projectsRef.current[0];
        if (curSel && curSel.agents.some((a) => a.mode === "sleep")) {
          void api.markProjectSeen(curSel.id);
        }
      }
      setMenu(null);
      setKbd(false);
      setView("compact");
    };

    subscribeGlobalToggle(() => {
      if (viewRef.current === "compact") {
        setView("expanded");
      } else {
        collapseNow();
      }
    }).then((fn) => {
      unsubToggle = fn;
    });

    subscribeWindowBlur(() => {
      if (viewRef.current !== "compact") {
        collapseNow();
      } else {
        setMenu(null);
      }
    }).then((fn) => {
      unsubBlur = fn;
    });

    return () => {
      unsubSnap?.();
      unsubToggle?.();
      unsubBlur?.();
    };
  }, []);

  // Auto-pop "call you" alert for 3.4s ONLY when alertKey itself changes (never cancelled by unrelated snapshots!)
  const alertKey = snap.alert
    ? `${snap.alert.project_id}:${snap.alert.session_id}:${snap.alert.triggered_at}`
    : null;
  useEffect(() => {
    if (!alertKey) {
      setAlertVisibleKey(null);
      return;
    }
    if (alertKey !== lastAlertKeyRef.current) {
      lastAlertKeyRef.current = alertKey;
      setAlertVisibleKey(alertKey);
      const t = window.setTimeout(() => {
        setAlertVisibleKey((cur) => (cur === alertKey ? null : cur));
      }, 3400);
      return () => window.clearTimeout(t);
    }
  }, [alertKey]);

  // Compact failed-join banner auto-clears after 4.2s (matches Main.dc.html), while full doctor card stays in expanded view
  const failKey =
    snap.join?.phase === "failed"
      ? `${snap.join.project_id}:${snap.join.updated_at}`
      : null;
  useEffect(() => {
    if (!failKey) {
      setFailTheater(false);
      return;
    }
    if (failKey !== lastFailKeyRef.current) {
      lastFailKeyRef.current = failKey;
      setFailTheater(true);
      const t = window.setTimeout(() => setFailTheater(false), 4200);
      return () => window.clearTimeout(t);
    }
  }, [failKey]);

  // Keep keyboard highlight locked to the same project ID across backend re-sorts
  useEffect(() => {
    setHiProjectId((cur) => resolveSelectedProjectId(snap.projects, cur));
  }, [snap.projects]);

  // Focus keyboard container when expanding
  useEffect(() => {
    if (view !== "compact" && rootRef.current) {
      try {
        rootRef.current.focus({ preventScroll: true });
      } catch {
        // ignore
      }
    }
  }, [view]);

  useEffect(() => {
    if (kbd && hiProjectId && rootRef.current) {
      const cards = rootRef.current.querySelectorAll<HTMLElement>("[data-pid]");
      for (const el of cards) {
        if (el.dataset.pid === hiProjectId) {
          el.scrollIntoView({ block: "nearest", behavior: "smooth" });
          break;
        }
      }
    }
  }, [hiProjectId, kbd]);

  const theme = localTheme ?? snap.prefs.theme;
  const egg = localEgg ?? snap.prefs.egg;
  const night = theme === "night";

  const T = useMemo(
    () =>
      night
        ? {
            fg: "#F5F5F7",
            fg2: "#8E8E93",
            fg3: "#636366",
            card: "#1C1C1E",
            cardOver: "#2C2C2E",
            wait: "#FFB340",
            ok: "#30D158",
            btnBg: "#F5F5F7",
            btnFg: "#000000",
            hover: "rgba(255,255,255,.05)",
            isl: "#000000",
            kbdRing: "#636366",
            shadow: "0 12px 32px rgba(0,0,0,.45)",
            border: "0.5px solid rgba(255,255,255,.09)",
          }
        : {
            fg: "#1D1D1F",
            fg2: "#6E6E73",
            fg3: "#8E8E93",
            card: "#F2F2F7",
            cardOver: "#E5E5EA",
            wait: "#B25000",
            ok: "#248A3D",
            btnBg: "#1D1D1F",
            btnFg: "#FFFFFF",
            hover: "rgba(0,0,0,.04)",
            isl: "#FFFFFF",
            kbdRing: "#AEAEB2",
            shadow: "0 12px 32px rgba(0,0,0,.18)",
            border: "0.5px solid rgba(0,0,0,.10)",
          },
    [night]
  );

  const N = night
    ? {
        sky: "#1E2A4A",
        orb: "#F4EFD8",
        glow: "0 0 0 3px rgba(244,239,216,.12)",
        orbX: 32,
        rot: -30,
        bite: 1,
        star: 1,
        cloud: 0,
        cloudX: 14,
        hill: "#2F4F3A",
        stem: "#2A4632",
        bloom: 0.25,
      }
    : {
        sky: "#8ED1FC",
        orb: "#FFD23F",
        glow: "0 0 0 3px rgba(255,210,63,.35)",
        orbX: 0,
        rot: 0,
        bite: 0,
        star: 0,
        cloud: 1,
        cloudX: 0,
        hill: "#6CC46A",
        stem: "#3E8E3E",
        bloom: 1,
      };

  const M = night
    ? { bg: "#2C2C2E", line: "#3A3A3C", fg: "#F5F5F7", fg2: "#8E8E93", field: "#1C1C1E" }
    : { bg: "#FFFFFF", line: "#D1D1D6", fg: "#1D1D1F", fg2: "#6E6E73", field: "#F2F2F7" };

  const projects = snap.projects;
  const isEmpty = projects.length === 0;
  const focusP: ProjectView | undefined = projects[0];
  const focusWaiting = Boolean(focusP && focusP.agents.some((a) => a.mode === "wait"));

  const miniSrc = useMemo(() => {
    if (!focusP) return [];
    const list = focusWaiting
      ? focusP.agents.filter((a) => a.mode === "wait")
      : focusP.agents.filter((a) => a.mode !== "sleep");
    return (list.length ? list : focusP.agents).slice(0, 4);
  }, [focusP, focusWaiting]);

  const sel = projects.find((p) => p.id === selId) ?? projects[0];

  const alertProj =
    alertVisibleKey && snap.alert
      ? projects.find((p) => p.id === snap.alert?.project_id)
      : undefined;
  const alertAgent = alertProj
    ? alertProj.agents.find((a) => a.id === snap.alert?.session_id) ??
      alertProj.agents.find((a) => a.mode === "wait") ??
      alertProj.agents[0]
    : undefined;

  const showAlert = view === "compact" && Boolean(alertProj && alertAgent);
  const showJump = view === "compact" && !showAlert && Boolean(jump);
  const theater = !showAlert && !showJump;
  const join = snap.join ?? null;
  const showJoining = view === "compact" && theater && join?.phase === "joining";
  const showJoined = view === "compact" && theater && join?.phase === "joined";
  const showFailed = view === "compact" && theater && join?.phase === "failed" && failTheater;
  const showDisconnected = view === "compact" && theater && !snap.daemon_ok;
  const showEmptyCompact =
    view === "compact" &&
    theater &&
    snap.daemon_ok &&
    !showJoining &&
    !showJoined &&
    !showFailed &&
    isEmpty;
  const showNormal =
    view === "compact" &&
    theater &&
    snap.daemon_ok &&
    !showJoining &&
    !showJoined &&
    !showFailed &&
    !isEmpty;

  const dragActive = draggingId !== null && (view === "expanded" || view === "detail");

  const getOpenAgentId = (p: ProjectView): string | null =>
    resolveOpenAgentId(p, openAgentId[p.id]);

  // Compute compact capsule width; expanded/detail heights come from real DOM ResizeObserver below
  let w = 600;
  if (view === "compact") {
    w = showAlert
      ? 480
      : showJump || showJoining || showJoined || showFailed
      ? 420
      : showEmptyCompact || showDisconnected
      ? 360
      : focusWaiting
      ? 400
      : 370;
  } else if (view === "expanded" && isEmpty && join?.phase !== "failed") {
    w = 520;
  }

  // Real DOM measurement for expanded/detail views via ResizeObserver (replaces formula estimation)
  useLayoutEffect(() => {
    if (view === "compact") return;
    const el = contentRef.current;
    if (!el) return;

    const measure = () => {
      const nextH = clampExpandedHeight(el.offsetHeight, 36);
      setMeasuredH((cur) => (cur === nextH ? cur : nextH));
    };
    measure();

    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => measure());
    ro.observe(el);
    return () => ro.disconnect();
  }, [view, isEmpty, snap.daemon_ok, join?.phase, sel?.id]);

  const h = view === "compact" ? (showAlert ? 78 : 34) : measuredH;

  // Dynamically sync native Win32 window bounds:
  // - Expand / menu open / menu close in compact: apply immediately (transparent area never blocks clicks below)
  // - Collapse animation (expanded/detail/alert -> compact): wait for `transitionend` on `.island-shell` (with safety fallback)
  useEffect(() => {
    const padX = view === "compact" ? 0 : night ? 0 : 48;
    const padY = view === "compact" ? 0 : night ? 0 : 44;
    const targetW = menu ? Math.max(w + padX, 660) : w + padX;
    const targetH = menu ? Math.max(h + padY, 440) : h + padY;
    const prevSync = prevSyncRef.current;
    const nextSync: WindowSyncSnapshot = {
      view,
      shellW: w,
      shellH: h,
      hasMenu: Boolean(menu),
    };
    const focusable = view !== "compact" || Boolean(menu);
    const shouldFocus =
      (prevSync.view === "compact" && view !== "compact") || Boolean(menu);
    const plan = shouldDeferWindowShrink(prevSync, nextSync);
    prevSyncRef.current = nextSync;

    const sendDiag = () => {
      const el = rootRef.current;
      if (!el) return;
      const r = el.getBoundingClientRect();
      const cs = window.getComputedStyle(el);
      void api.reportFrontendDiag({
        view,
        shellWidth: Math.round(r.width),
        shellHeight: Math.round(r.height),
        shellLeft: Math.round(r.left),
        shellTop: Math.round(r.top),
        borderRadius: cs.borderRadius,
        background: cs.backgroundColor,
        text: (el.innerText || "").replace(/\s+/g, " ").trim().slice(0, 120),
        projectCount: projects.length,
      });
    };

    if (plan.defer) {
      const el = rootRef.current;
      let settled = false;
      const pending = new Set<string>(plan.waitProps);
      const finish = () => {
        if (settled) return;
        settled = true;
        window.clearTimeout(fallbackTimer);
        el?.removeEventListener("transitionend", onTransitionEnd);
        void api.setWindowBounds(targetW, targetH, false, false).then(sendDiag);
      };
      const onTransitionEnd = (ev: TransitionEvent) => {
        if (ev.target !== el) return;
        pending.delete(ev.propertyName);
        if (pending.size === 0) {
          finish();
        }
      };
      const fallbackTimer = window.setTimeout(finish, 750);
      el?.addEventListener("transitionend", onTransitionEnd);
      return () => {
        settled = true;
        window.clearTimeout(fallbackTimer);
        el?.removeEventListener("transitionend", onTransitionEnd);
      };
    }

    void api.setWindowBounds(targetW, targetH, focusable, shouldFocus).then(sendDiag);
  }, [w, h, view, night, showAlert, menu, projects.length]);

  const leaveDetail = (pid: string) => {
    const p = projects.find((x) => x.id === pid);
    if (!p) return;
    if (p.agents.some((a) => a.mode === "sleep")) {
      void api.markProjectSeen(pid);
    }
  };

  const handleGo = async (pid: string, sessionId?: string | null) => {
    const p = projects.find((x) => x.id === pid);
    if (!p) return;
    leaveDetail(pid);
    setMenu(null);
    setView("compact");
    setKbd(false);
    const res = await api.jumpProject(pid, sessionId ?? null);
    setJump({
      pid,
      ok: res.ok,
      usedFallback: res.used_fallback,
      name: p.name,
      color: p.color,
      target: res.message,
    });
    window.setTimeout(() => {
      setJump((cur) => (cur && cur.pid === pid ? null : cur));
    }, 2200);
  };

  const handleToggleTheme = (e: React.MouseEvent) => {
    e.stopPropagation();
    const now = Date.now();
    clickTimesRef.current = clickTimesRef.current.filter((t) => now - t < 2500).concat(now);
    const nextTheme = night ? "day" : "night";
    setLocalTheme(nextTheme);
    void api.toggleTheme();
    if (clickTimesRef.current.length >= 5) {
      clickTimesRef.current = [];
      setLocalEgg(!egg);
      setParty(true);
      void api.toggleEgg();
      window.setTimeout(() => setParty(false), 1400);
    }
  };

  const handleCopyOnboard = (e: React.MouseEvent) => {
    e.stopPropagation();
    try {
      void navigator.clipboard.writeText("接入灵动岛");
    } catch {
      // ignore
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 2600);
  };

  const handleAddTodo = (pid: string | null, rawText: string) => {
    const val = rawText.trim();
    if (!val) return;
    setDrafts((prev) => ({ ...prev, [pid ?? "_"]: "" }));
    void api.addTodo(val, pid);
  };

  const openCtx = (kind: "project" | "island", pid?: string) => (e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const rect = stageRef.current?.getBoundingClientRect();
    const curW = rect?.width || 640;
    const postW = Math.max(curW, 640);
    const postH = Math.max(rect?.height || 420, 420);
    // Account for centered window expansion when right-clicking the narrow compact pill
    const shiftX = (postW - curW) / 2;
    const x = Math.max(8, Math.min(e.clientX - (rect?.left || 0) + shiftX, postW - 218));
    const y = Math.max(36, Math.min(e.clientY - (rect?.top || 0), postH - 200));
    const nm = pid ? projects.find((q) => q.id === pid)?.name ?? "" : "";
    setRenameText(nm);
    setMenu({ kind, pid, x: Math.round(x), y: Math.round(y), renaming: false });
  };

  const onRootKey = (e: React.KeyboardEvent) => {
    const tg = e.target as HTMLElement | null;
    if (tg && tg.tagName === "INPUT") {
      if (e.key === "Escape") {
        tg.blur();
      }
      return;
    }
    const key = e.key;
    if (menu && key === "Escape") {
      setMenu(null);
      return;
    }
    if (view === "compact") {
      if (key === "Enter" || key === " ") {
        e.preventDefault();
        setView("expanded");
      }
      return;
    }
    if (view === "expanded") {
      if (key === "ArrowDown" || key === "ArrowUp") {
        e.preventDefault();
        const nextId = stepProjectSelection(
          projects,
          hiProjectId,
          kbd,
          key === "ArrowDown" ? 1 : -1
        );
        if (!nextId) return;
        setKbd(true);
        setHiProjectId(nextId);
      } else if (key === "Enter" && kbd && hiProjectId) {
        const targetProj = projects.find((p) => p.id === hiProjectId);
        if (targetProj) {
          e.preventDefault();
          setSelId(targetProj.id);
          setView("detail");
        }
      } else if (key === "Escape") {
        setView("compact");
        setKbd(false);
      }
      return;
    }
    if (view === "detail" && sel) {
      if (key === "Escape" || key === "ArrowLeft") {
        e.preventDefault();
        leaveDetail(sel.id);
        setView("expanded");
      } else if (key === "Enter") {
        e.preventDefault();
        const sid = getOpenAgentId(sel);
        void handleGo(sel.id, sid);
      } else if ((key === "ArrowDown" || key === "ArrowUp") && sel.agents.length > 0) {
        e.preventDefault();
        const nextSid = stepAgentSelection(
          sel.agents,
          getOpenAgentId(sel),
          key === "ArrowDown" ? 1 : -1
        );
        setOpenAgentId((prev) => ({ ...prev, [sel.id]: nextSid }));
      }
    }
  };

  // Drag-to-scroll handlers (matching Main.dc.html: allow drag-scrolling over project/agent rowbtn cards)
  const dsDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.pointerType !== "mouse" || e.button !== 0) return;
    const t = e.target as HTMLElement | null;
    if (t?.closest('input,[draggable="true"]')) return;
    dragScrollRef.current = {
      el: e.currentTarget,
      y: e.clientY,
      top: e.currentTarget.scrollTop,
      moved: false,
      id: e.pointerId,
    };
  };
  const dsMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const d = dragScrollRef.current;
    if (!d) return;
    const dy = e.clientY - d.y;
    if (!d.moved && Math.abs(dy) > 5) {
      d.moved = true;
      try {
        d.el.setPointerCapture(d.id);
      } catch {
        // ignore
      }
    }
    if (d.moved) d.el.scrollTop = d.top - dy;
  };
  const dsUp = () => {
    if (dragScrollRef.current?.moved) {
      justDraggedRef.current = true;
      window.setTimeout(() => {
        justDraggedRef.current = false;
      }, 0);
    }
    dragScrollRef.current = null;
  };
  const dsClickCapture = (e: React.MouseEvent) => {
    if (justDraggedRef.current) {
      e.preventDefault();
      e.stopPropagation();
    }
  };

  const renderTodoRow = (t: TodoItem) => (
    <div
      key={t.id}
      draggable
      onDragStart={(e) => {
        try {
          e.dataTransfer.setData("text/plain", t.id);
          e.dataTransfer.effectAllowed = "move";
        } catch {
          // ignore
        }
        setDraggingId(t.id);
      }}
      onDragEnd={() => {
        setDraggingId(null);
        setDragOverKey(null);
      }}
      style={{
        display: "flex",
        alignItems: "center",
        height: 30,
        fontSize: 13,
        cursor: "grab",
        opacity: draggingId === t.id ? 0.35 : 1,
      }}
    >
      <button
        aria-label={t.done ? "标为未完成" : "标为完成"}
        onClick={() => void api.toggleTodo(t.id)}
        style={{
          all: "unset",
          cursor: "pointer",
          width: 26,
          height: 30,
          display: "flex",
          alignItems: "center",
          flex: "none",
        }}
      >
        <span
          style={{
            width: 14,
            height: 14,
            boxSizing: "border-box",
            borderRadius: "50%",
            border: `1.5px solid ${t.done ? T.ok : T.fg2}`,
            background: t.done ? T.ok : "transparent",
            transition: "all .25s",
          }}
        />
      </button>
      <span
        style={{
          ...SINGLE_LINE,
          flex: 1,
          color: t.done ? T.fg3 : T.fg,
          textDecoration: t.done ? "line-through" : "none",
        }}
      >
        {t.text}
      </span>
    </div>
  );

  const menuProj = menu?.kind === "project" ? projects.find((p) => p.id === menu.pid) : undefined;
  const targetProject = projects.find((p) => p.id === looseTarget);

  return (
    <div ref={stageRef} className="island-stage" onClick={() => menu && setMenu(null)}>
      <div
        ref={rootRef}
        tabIndex={0}
        className={`island-shell${party ? " party" : ""}`}
        onKeyDown={onRootKey}
        onContextMenu={openCtx("island")}
        onClick={() => {
          if (view !== "compact") return;
          if (showAlert && alertProj) {
            setSelId(alertProj.id);
            setAlertVisibleKey(null);
            void api.clearAlert();
            setView("detail");
            return;
          }
          setView("expanded");
        }}
        style={{
          width: w,
          height: h,
          background: view === "compact" ? "#000000" : T.isl,
          borderRadius: `0 0 ${view === "compact" ? (showAlert ? 26 : 18) : 34}px ${
            view === "compact" ? (showAlert ? 26 : 18) : 34
          }px`,
          color: T.fg,
          cursor: view === "compact" ? "pointer" : "default",
          boxShadow: view === "compact" ? "none" : night ? "none" : "0 10px 28px rgba(0,0,0,.14)",
          border: view === "compact" ? "none" : night ? "none" : "0.5px solid rgba(0,0,0,.08)",
          borderTop: "none",
          ["--hov" as string]: T.hover,
          ["--fgh" as string]: T.fg,
          ["--cp-hov" as string]: night ? "#3A3A3C" : "#D1D1D6",
        }}
      >
        {/* COMPACT: Disconnected */}
        {showDisconnected && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 13 }}>
              <span
                style={{
                  width: 10,
                  height: 10,
                  borderRadius: "50%",
                  boxSizing: "border-box",
                  border: "2px solid #FFB340",
                }}
              />
              灵动岛
            </span>
            <span style={{ fontSize: 12, color: "#FFB340" }}>没连上</span>
          </button>
        )}

        {/* COMPACT: Empty cold start (First.dc.html) */}
        {showEmptyCompact && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                color: "#8E8E93",
              }}
            >
              <svg className="dash" aria-hidden="true" width="12" height="12" viewBox="0 0 12 12">
                <circle
                  cx="6"
                  cy="6"
                  r="4.8"
                  fill="none"
                  stroke="#636366"
                  strokeWidth="1.5"
                  strokeDasharray="2.5 2.5"
                />
              </svg>
              空的
            </span>
            <span className="blob sm sleep" style={{ background: "#636366" }}>
              <i />
              <i />
            </span>
          </button>
        )}

        {/* COMPACT: Normal */}
        {showNormal && focusP && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                minWidth: 0,
                flex: 1,
                marginRight: 8,
              }}
            >
              <span
                style={{
                  width: 8,
                  height: 8,
                  borderRadius: "50%",
                  background: focusP.color,
                  flex: "none",
                }}
              />
              <span style={SINGLE_LINE}>{focusP.name}</span>
            </span>
            <span style={{ display: "flex", alignItems: "center", gap: 5, flex: "none" }}>
              {focusWaiting && (
                <span style={{ fontSize: 12, color: "#FFB340", marginRight: 3 }}>等你</span>
              )}
              {miniSrc.map((a) => (
                <span
                  key={a.key}
                  className={blobClass(a.mode, true, egg)}
                  style={{ background: a.color }}
                >
                  <i />
                  <i />
                </span>
              ))}
              {projects.length > 1 && (
                <span style={{ fontSize: 11, color: "#8E8E93", marginLeft: 5 }}>
                  +{projects.length - 1}
                </span>
              )}
            </span>
          </button>
        )}

        {/* COMPACT: Call-you alert banner */}
        {showAlert && alertProj && alertAgent && (
          <button
            aria-label="查看等你的 agent"
            onClick={(e) => {
              e.stopPropagation();
              setSelId(alertProj.id);
              setAlertVisibleKey(null);
              void api.clearAlert();
              setView("detail");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: h,
              display: "flex",
              flexDirection: "column",
              padding: "0 18px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                height: 34,
                display: "flex",
                alignItems: "center",
                justifyContent: "space-between",
              }}
            >
              <span
                style={{
                  display: "flex",
                  alignItems: "center",
                  gap: 8,
                  fontSize: 13,
                  minWidth: 0,
                  flex: 1,
                  marginRight: 8,
                }}
              >
                <span
                  style={{
                    width: 8,
                    height: 8,
                    borderRadius: "50%",
                    background: alertProj.color,
                    flex: "none",
                  }}
                />
                <span style={SINGLE_LINE}>{alertProj.name}</span>
              </span>
              <span style={{ fontSize: 12, color: "#FFB340", flex: "none" }}>等你</span>
            </span>
            <span
              className="fade"
              style={{ display: "flex", alignItems: "center", gap: 12, height: 36, minWidth: 0 }}
            >
              <span
                className={`${blobClass(
                  alertAgent.mode,
                  false,
                  egg,
                  accessoryIndexForSession(alertAgent.id)
                )} alertjump`}
                style={{ background: alertAgent.color }}
              >
                <i />
                <i />
                <span className="bub">!</span>
              </span>
              <span style={{ ...SINGLE_LINE, flex: 1, fontSize: 14 }}>{alertAgent.label}</span>
              <span
                style={{
                  fontSize: 11,
                  color: "#8E8E93",
                  fontFamily: "ui-monospace, Consolas, monospace",
                  flex: "none",
                }}
              >
                {alertAgent.harness}
              </span>
            </span>
          </button>
        )}

        {/* COMPACT: Jump feedback */}
        {showJump && jump && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                minWidth: 0,
                flex: 1,
                marginRight: 8,
              }}
            >
              <svg
                aria-hidden="true"
                width="13"
                height="13"
                viewBox="0 0 24 24"
                fill="none"
                stroke={jump.color}
                strokeWidth="2.6"
                strokeLinecap="round"
                strokeLinejoin="round"
                style={{ flex: "none" }}
              >
                <path d="M5 12h14M13 6l6 6-6 6" />
              </svg>
              <span style={SINGLE_LINE}>前往 {jump.name}</span>
            </span>
            <span
              style={{
                ...SINGLE_LINE,
                maxWidth: 180,
                flex: "none",
                fontSize: 12,
                color: jump.usedFallback ? "#FFB340" : "#8E8E93",
              }}
            >
              {jump.target}
            </span>
          </button>
        )}

        {/* COMPACT: Joining theater */}
        {showJoining && join && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                minWidth: 0,
                flex: 1,
                marginRight: 8,
              }}
            >
              <svg
                className="spin"
                aria-hidden="true"
                width="14"
                height="14"
                viewBox="0 0 14 14"
                style={{ flex: "none" }}
              >
                <circle cx="7" cy="7" r="5.5" fill="none" stroke="#3A3A3C" strokeWidth="2" />
                <circle
                  cx="7"
                  cy="7"
                  r="5.5"
                  fill="none"
                  stroke={join.color}
                  strokeWidth="2"
                  strokeLinecap="round"
                  strokeDasharray="10 30"
                />
              </svg>
              <span style={SINGLE_LINE}>{join.name}</span>
            </span>
            <span style={{ fontSize: 12, color: "#8E8E93", flex: "none" }}>加入中</span>
          </button>
        )}

        {/* COMPACT: Joined ripple + hop-in */}
        {showJoined && join && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                minWidth: 0,
                flex: 1,
                marginRight: 8,
              }}
            >
              <span
                style={{
                  position: "relative",
                  width: 9,
                  height: 9,
                  display: "inline-block",
                  flex: "none",
                }}
              >
                <span className="rip" style={{ background: join.color }} />
                <span
                  className="pop"
                  style={{
                    position: "absolute",
                    inset: 0,
                    borderRadius: "50%",
                    background: join.color,
                  }}
                />
              </span>
              <span style={SINGLE_LINE}>{join.name}</span>
            </span>
            <span style={{ display: "flex", alignItems: "center", gap: 7, flex: "none" }}>
              <span style={{ fontSize: 12, color: "#30D158" }}>已接入</span>
              <span className="hopin">
                <span className="blob sm hop" style={{ background: join.creature }}>
                  <i />
                  <i />
                </span>
              </span>
            </span>
          </button>
        )}

        {/* COMPACT: Join failed */}
        {showFailed && join && (
          <button
            aria-label="展开灵动岛"
            onClick={(e) => {
              e.stopPropagation();
              setView("expanded");
            }}
            style={{
              all: "unset",
              boxSizing: "border-box",
              cursor: "pointer",
              width: "100%",
              height: 34,
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              padding: "0 16px",
              color: "#F5F5F7",
            }}
          >
            <span
              className="shake"
              style={{
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                minWidth: 0,
                flex: 1,
                marginRight: 8,
              }}
            >
              <span
                style={{
                  width: 12,
                  height: 12,
                  borderRadius: "50%",
                  boxSizing: "border-box",
                  border: "2px solid #FFB340",
                  flex: "none",
                }}
              />
              <span style={SINGLE_LINE}>{join.name}</span>
            </span>
            <span style={{ display: "flex", alignItems: "center", gap: 7, flex: "none" }}>
              <span style={{ fontSize: 12, color: "#FFB340" }}>没接上</span>
              <span style={{ position: "relative", display: "inline-flex" }}>
                <span className="blob sm think" style={{ background: join.creature }}>
                  <i />
                  <i />
                </span>
                <span
                  className="wait"
                  style={{
                    position: "absolute",
                    top: -8,
                    left: 9,
                    width: 11,
                    height: 11,
                    borderRadius: "50%",
                    background: "#FFB340",
                    color: "#3a2400",
                    fontSize: 9,
                    fontWeight: 700,
                    lineHeight: "11px",
                    textAlign: "center",
                  }}
                >
                  ?
                </span>
              </span>
            </span>
          </button>
        )}

        {/* EXPANDED VIEW */}
        {view === "expanded" && (
          <div className="fade" style={{ padding: "0 12px" }}>
            <div
              onClick={() => {
                setView("compact");
                setKbd(false);
              }}
              style={{
                height: 36,
                display: "flex",
                justifyContent: "flex-end",
                alignItems: "center",
                gap: 2,
                cursor: "pointer",
              }}
            >
              {/* Day / Night capsule toggle (with 5-click Easter egg) */}
              <button
                aria-label={night ? "切换到白天" : "切换到夜间"}
                onClick={handleToggleTheme}
                style={{
                  all: "unset",
                  cursor: "pointer",
                  width: 60,
                  height: 28,
                  borderRadius: 14,
                  position: "relative",
                  overflow: "hidden",
                  background: N.sky,
                  flex: "none",
                  marginRight: 2,
                }}
              >
                <span className="star" style={{ left: 9, top: 7, opacity: N.star }} />
                <span
                  className="star"
                  style={{ left: 18, top: 14, opacity: N.star, animationDelay: ".7s" }}
                />
                <span
                  className="star"
                  style={{ left: 27, top: 5, opacity: N.star, animationDelay: "1.3s" }}
                />
                <span
                  style={{
                    position: "absolute",
                    top: 7,
                    left: 34,
                    width: 17,
                    height: 6,
                    borderRadius: 6,
                    background: "#FFFFFF",
                    opacity: N.cloud,
                    transform: `translateX(${N.cloudX}px)`,
                    transition: "opacity .5s, transform .7s",
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    top: 5,
                    left: 6,
                    width: 15,
                    height: 15,
                    borderRadius: "50%",
                    overflow: "hidden",
                    background: N.orb,
                    boxShadow: N.glow,
                    transform: `translateX(${N.orbX}px) rotate(${N.rot}deg)`,
                    transition:
                      "transform .75s cubic-bezier(.3,1.45,.5,1), background-color .6s, box-shadow .6s",
                  }}
                >
                  <span
                    style={{
                      position: "absolute",
                      top: -4,
                      left: 5,
                      width: 14,
                      height: 14,
                      borderRadius: "50%",
                      background: N.sky,
                      transform: `scale(${N.bite})`,
                      transformOrigin: "75% 25%",
                      transition: "transform .6s, background-color .55s",
                    }}
                  />
                </span>
                <span
                  style={{
                    position: "absolute",
                    left: -10,
                    right: -10,
                    bottom: -12,
                    height: 20,
                    borderRadius: "50%",
                    background: N.hill,
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 3,
                    left: 39,
                    width: 1.5,
                    height: 5,
                    background: N.stem,
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 7,
                    left: 37,
                    width: 5.5,
                    height: 5.5,
                    borderRadius: "50%",
                    background: "#FF8FB1",
                    transform: `scale(${N.bloom})`,
                    transition: "transform .5s cubic-bezier(.3,1.7,.5,1) .25s",
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 2,
                    left: 48,
                    width: 1.5,
                    height: 6,
                    background: N.stem,
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 7,
                    left: 46,
                    width: 5.5,
                    height: 5.5,
                    borderRadius: "50%",
                    background: "#FFD23F",
                    transform: `scale(${N.bloom})`,
                    transition: "transform .5s cubic-bezier(.3,1.7,.5,1) .35s",
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 3,
                    left: 15,
                    width: 1.5,
                    height: 4,
                    background: N.stem,
                  }}
                />
                <span
                  style={{
                    position: "absolute",
                    bottom: 6,
                    left: 13,
                    width: 5,
                    height: 5,
                    borderRadius: "50%",
                    background: "#FFFFFF",
                    transform: `scale(${N.bloom})`,
                    transition: "transform .5s cubic-bezier(.3,1.7,.5,1) .15s",
                  }}
                />
              </button>
              <button
                className="ghost"
                aria-label="收起"
                onClick={(e) => {
                  e.stopPropagation();
                  setView("compact");
                  setKbd(false);
                }}
                style={{
                  all: "unset",
                  cursor: "pointer",
                  width: 44,
                  height: 32,
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "center",
                  color: T.fg2,
                }}
              >
                <svg
                  aria-hidden="true"
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2.4"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                >
                  <path d="M6 15l6-6 6 6" />
                </svg>
              </button>
            </div>

            {!snap.daemon_ok && isEmpty ? (
              <div
                ref={contentRef}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  alignItems: "center",
                  padding: "16px 24px 28px",
                  textAlign: "center",
                }}
              >
                <span className="blob disconnected" style={{ background: "#8E8E93" }}>
                  <i />
                  <i />
                  <span className="bub">?</span>
                </span>
                <div style={{ fontSize: 14, fontWeight: 600, marginTop: 14 }}>灵动岛后台服务没连上</div>
                <div style={{ fontSize: 12, color: T.fg2, marginTop: 6 }}>
                  127.0.0.1:{snap.daemon_port} 无响应，请重启应用或运行 island doctor
                </div>
              </div>
            ) : isEmpty && join?.phase !== "failed" ? (
              /* Cold-start empty state (First.dc.html) */
              <div
                ref={contentRef}
                style={{
                  display: "flex",
                  flexDirection: "column",
                  alignItems: "center",
                  padding: "4px 24px 26px",
                  textAlign: "center",
                }}
              >
                <div style={{ display: "flex", gap: 14, alignItems: "flex-end", height: 30 }}>
                  <span className="blob sleep" style={{ background: "#E8906B" }}>
                    <i />
                    <i />
                    <span className="zz">z</span>
                  </span>
                  <span className="blob think" style={{ background: "#7FA7E0" }}>
                    <i />
                    <i />
                  </span>
                  <span className="blob sleep" style={{ background: "#5CC3A0" }}>
                    <i />
                    <i />
                    <span className="zz" style={{ animationDelay: "1.1s" }}>
                      z
                    </span>
                  </span>
                </div>
                <div style={{ fontSize: 13, color: T.fg2, marginTop: 16 }}>对你的 agent 说一句</div>
                <div
                  style={{
                    marginTop: 12,
                    display: "flex",
                    alignItems: "center",
                    gap: 6,
                    background: T.card,
                    borderRadius: 16,
                    padding: "6px 6px 6px 18px",
                  }}
                >
                  <span style={{ fontSize: 17, fontWeight: 600, letterSpacing: ".5px" }}>
                    接入灵动岛
                  </span>
                  <span style={{ width: 10 }} />
                  <button
                    className="cp"
                    onClick={handleCopyOnboard}
                    style={{
                      all: "unset",
                      cursor: "pointer",
                      height: 32,
                      padding: "0 14px",
                      borderRadius: 12,
                      display: "flex",
                      alignItems: "center",
                      gap: 6,
                      fontSize: 12,
                      color: copied ? "#30D158" : T.fg,
                      background: night ? "#2C2C2E" : "#E5E5EA",
                      transition: "background-color .2s",
                    }}
                  >
                    {copied && (
                      <svg
                        aria-hidden="true"
                        width="12"
                        height="12"
                        viewBox="0 0 24 24"
                        fill="none"
                        stroke="currentColor"
                        strokeWidth="3"
                        strokeLinecap="round"
                        strokeLinejoin="round"
                      >
                        <path d="M5 12l5 5 9-10" />
                      </svg>
                    )}
                    {copied ? "已复制" : "复制"}
                  </button>
                </div>
                <div style={{ fontSize: 12, color: T.fg2, marginTop: 12 }}>
                  它会装好 hook、跑一遍自检，再把当前项目挂上来
                </div>
              </div>
            ) : (
              <div
                className="sc"
                onPointerDown={dsDown}
                onPointerMove={dsMove}
                onPointerUp={dsUp}
                onPointerCancel={dsUp}
                onClickCapture={dsClickCapture}
                style={{ height: h - 36, boxSizing: "border-box" }}
              >
                <div
                  ref={contentRef}
                  style={{ display: "flex", flexDirection: "column", gap: 8, paddingBottom: 22 }}
                >
                  {/* Failed onboarding doctor card */}
                  {join?.phase === "failed" && (() => {
                    const doctorMeta = formatDoctorFailureMeta(join.config_path, join.doctor_step);
                    return (
                    <div
                      className="enter"
                      style={{
                        background: T.card,
                        border: `1.5px solid ${T.wait}`,
                        borderRadius: 22,
                        padding: "12px 14px",
                      }}
                    >
                      <div style={{ display: "flex", alignItems: "center", gap: 8, minWidth: 0 }}>
                        <span
                          style={{
                            width: 10,
                            height: 10,
                            borderRadius: "50%",
                            boxSizing: "border-box",
                            border: `2px solid ${T.wait}`,
                            flex: "none",
                          }}
                        />
                        <span style={{ ...SINGLE_LINE, fontSize: 15, fontWeight: 600 }}>
                          {join.name}
                        </span>
                        {join.desc && (
                          <span style={{ ...SINGLE_LINE, flex: 1, fontSize: 12, color: T.fg2 }}>
                            {join.desc}
                          </span>
                        )}
                        {!join.desc && <span style={{ flex: 1 }} />}
                        <span style={{ fontSize: 12, color: T.wait, flex: "none" }}>没接上</span>
                      </div>
                      <div
                        style={{
                          display: "flex",
                          alignItems: "center",
                          gap: 10,
                          marginTop: 18,
                          minWidth: 0,
                        }}
                      >
                        <span className="blob think" style={{ background: join.creature }}>
                          <i />
                          <i />
                          <span className="bub">?</span>
                        </span>
                        <span style={{ ...SINGLE_LINE, flex: 1, fontSize: 13 }}>
                          {join.reason ?? "接入自检未通过"}
                        </span>
                      </div>
                      {doctorMeta && (
                        <div
                          style={{
                            ...SINGLE_LINE,
                            fontSize: 12,
                            color: T.fg2,
                            marginTop: 6,
                            paddingLeft: 36,
                            fontFamily: "ui-monospace, Consolas, monospace",
                          }}
                        >
                          {doctorMeta}
                        </div>
                      )}
                      <div style={{ display: "flex", gap: 8, marginTop: 12, paddingLeft: 36 }}>
                        <button
                          onClick={() => void api.retryDoctor(join.project_path ?? null)}
                          style={{
                            all: "unset",
                            cursor: "pointer",
                            background: T.btnBg,
                            color: T.btnFg,
                            fontSize: 12,
                            fontWeight: 600,
                            height: 30,
                            padding: "0 16px",
                            borderRadius: 15,
                            display: "flex",
                            alignItems: "center",
                          }}
                        >
                          重试
                        </button>
                        <button
                          className="ghost"
                          onClick={() => void api.dismissJoin()}
                          style={{
                            all: "unset",
                            cursor: "pointer",
                            color: T.fg2,
                            fontSize: 12,
                            height: 30,
                            padding: "0 12px",
                            borderRadius: 15,
                            display: "flex",
                            alignItems: "center",
                          }}
                        >
                          忽略
                        </button>
                      </div>
                    </div>
                    );
                  })()}

                  {/* Registered project cards */}
                  {projects.map((p) => {
                    const isOver = dragActive && dragOverKey === p.id;
                    const noteColor =
                      p.score === 0 ? T.wait : p.score === 2 ? T.ok : T.fg2;
                    const cls = [
                      snap.fresh_project_id === p.id ? "enter" : "",
                      snap.alert?.project_id === p.id ? "ping" : "",
                    ]
                      .filter(Boolean)
                      .join(" ");

                    return (
                      <div
                        key={p.id}
                        className={cls}
                        data-pid={p.id}
                        onContextMenu={openCtx("project", p.id)}
                        onDragOver={(e) => {
                          if (!draggingId) return;
                          e.preventDefault();
                          if (dragOverKey !== p.id) setDragOverKey(p.id);
                        }}
                        onDragLeave={() => {
                          if (dragOverKey === p.id) setDragOverKey(null);
                        }}
                        onDrop={(e) => {
                          e.preventDefault();
                          if (draggingId) {
                            void api.moveTodo(draggingId, p.id);
                            setDraggingId(null);
                            setDragOverKey(null);
                          }
                        }}
                        style={{
                          background: isOver ? T.cardOver : T.card,
                          border: `1.5px solid ${
                            isOver ? p.color : kbd && hiProjectId === p.id ? T.kbdRing : "transparent"
                          }`,
                          borderRadius: 22,
                          transition: "background-color .2s, border-color .2s",
                        }}
                      >
                        <button
                          className="rowbtn"
                          onClick={() => {
                            setSelId(p.id);
                            setKbd(false);
                            setHiProjectId(p.id);
                            setView("detail");
                          }}
                        >
                          <div
                            style={{
                              display: "flex",
                              alignItems: "baseline",
                              gap: 8,
                              minWidth: 0,
                            }}
                          >
                            <span
                              style={{
                                width: 8,
                                height: 8,
                                borderRadius: "50%",
                                background: p.color,
                                alignSelf: "center",
                                flex: "none",
                              }}
                            />
                            <span
                              style={{
                                ...SINGLE_LINE,
                                maxWidth: 220,
                                fontSize: 15,
                                fontWeight: 600,
                                color: T.fg,
                              }}
                            >
                              {p.name}
                            </span>
                            <span style={{ ...SINGLE_LINE, flex: 1, fontSize: 12, color: T.fg2 }}>
                              {p.desc}
                            </span>
                            <span
                              style={{
                                ...SINGLE_LINE,
                                maxWidth: 140,
                                flex: "none",
                                fontSize: 12,
                                color: noteColor,
                              }}
                            >
                              {p.note}
                            </span>
                          </div>
                          {p.agents.length > 0 && (
                            <div
                              style={{
                                display: "flex",
                                gap: 18,
                                marginTop: 16,
                                flexWrap: "wrap",
                              }}
                            >
                              {p.agents.map((a) => (
                                <div
                                  key={a.key}
                                  className={a.leaving ? "bye" : ""}
                                  style={{
                                    display: "flex",
                                    alignItems: "center",
                                    gap: 8,
                                    height: 26,
                                    minWidth: 0,
                                    maxWidth: "100%",
                                  }}
                                >
                                  <span
                                    className={blobClass(
                                      a.mode,
                                      false,
                                      egg,
                                      accessoryIndexForSession(a.id)
                                    )}
                                    style={{ background: a.color }}
                                  >
                                    <i />
                                    <i />
                                    {a.mode === "wait" && <span className="bub">!</span>}
                                    {(a.mode === "uncertain" || a.mode === "disconnected") && (
                                      <span className="bub">?</span>
                                    )}
                                    {a.mode === "sleep" && <span className="zz">z</span>}
                                  </span>
                                  <span
                                    style={{
                                      ...SINGLE_LINE,
                                      fontSize: 12,
                                      color: a.mode === "sleep" ? T.fg2 : T.fg,
                                      maxWidth: 180,
                                    }}
                                  >
                                    {expandedAgentRowText(a)}
                                  </span>
                                  <span
                                    style={{
                                      fontSize: 11,
                                      color: T.fg2,
                                      fontFamily: "ui-monospace, Consolas, monospace",
                                      flex: "none",
                                    }}
                                  >
                                    {a.remote_host ? `${a.harness}@${a.remote_host}` : a.harness}
                                  </span>
                                </div>
                              ))}
                            </div>
                          )}
                        </button>

                        {/* Project inline todos */}
                        <div style={{ padding: "0 14px 6px", display: "flex", flexDirection: "column" }}>
                          {p.todos.map(renderTodoRow)}
                          <label style={{ display: "flex", alignItems: "center", height: 30 }}>
                            <span
                              aria-hidden="true"
                              style={{ width: 26, color: T.fg3, fontSize: 15, flex: "none" }}
                            >
                              +
                            </span>
                            <input
                              aria-label={`给 ${p.name} 记一笔`}
                              value={drafts[p.id] ?? ""}
                              onChange={(e) =>
                                setDrafts((prev) => ({ ...prev, [p.id]: e.target.value }))
                              }
                              onKeyDown={(e) => {
                                if (e.key === "Enter") handleAddTodo(p.id, drafts[p.id] ?? "");
                              }}
                              placeholder="记一笔"
                              style={{ all: "unset", flex: 1, fontSize: 13, color: T.fg }}
                            />
                          </label>
                        </div>
                      </div>
                    );
                  })}

                  {/* Loose todos ("随手记") */}
                  <div
                    onDragOver={(e) => {
                      if (!draggingId) return;
                      e.preventDefault();
                      if (dragOverKey !== "loose") setDragOverKey("loose");
                    }}
                    onDragLeave={() => {
                      if (dragOverKey === "loose") setDragOverKey(null);
                    }}
                    onDrop={(e) => {
                      e.preventDefault();
                      if (draggingId) {
                        void api.moveTodo(draggingId, null);
                        setDraggingId(null);
                        setDragOverKey(null);
                      }
                    }}
                    style={{
                      background: dragActive && dragOverKey === "loose" ? T.cardOver : T.card,
                      border: `1.5px solid ${
                        dragActive && dragOverKey === "loose" ? T.fg2 : "transparent"
                      }`,
                      borderRadius: 22,
                      padding: "12px 14px 8px",
                      transition: "background-color .2s, border-color .2s",
                    }}
                  >
                    <div style={{ fontSize: 12, lineHeight: "20px", color: T.fg2 }}>随手记</div>
                    {snap.loose_todos.map(renderTodoRow)}
                    <div style={{ display: "flex", alignItems: "center", height: 32 }}>
                      <span
                        aria-hidden="true"
                        style={{ width: 26, color: T.fg2, fontSize: 15, flex: "none" }}
                      >
                        +
                      </span>
                      <input
                        aria-label="记一笔"
                        value={drafts._ ?? ""}
                        onChange={(e) => setDrafts((prev) => ({ ...prev, _: e.target.value }))}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") {
                            handleAddTodo(looseTarget, drafts._ ?? "");
                            setLooseTarget(null);
                          }
                        }}
                        placeholder={targetProject ? `记到 ${targetProject.name}` : "记一笔"}
                        style={{ all: "unset", flex: 1, fontSize: 13, color: T.fg }}
                      />
                      {projects.map((p) => {
                        const active = looseTarget === p.id;
                        return (
                          <button
                            key={p.id}
                            aria-label={`记到 ${p.name}`}
                            onClick={() => setLooseTarget((cur) => (cur === p.id ? null : p.id))}
                            style={{
                              all: "unset",
                              cursor: "pointer",
                              width: 24,
                              height: 32,
                              display: "flex",
                              alignItems: "center",
                              justifyContent: "center",
                            }}
                          >
                            <span
                              style={{
                                width: 8,
                                height: 8,
                                borderRadius: "50%",
                                background: p.color,
                                boxShadow: active
                                  ? `0 0 0 2px ${T.card}, 0 0 0 3.5px ${p.color}`
                                  : "none",
                                transition: "box-shadow .2s",
                              }}
                            />
                          </button>
                        );
                      })}
                    </div>
                  </div>
                </div>
              </div>
            )}
          </div>
        )}

        {/* DETAIL VIEW */}
        {view === "detail" && sel && (
          <div className="fade" style={{ padding: "0 12px" }}>
            <div
              onClick={() => {
                leaveDetail(sel.id);
                setView("compact");
                setKbd(false);
              }}
              style={{
                height: 36,
                display: "flex",
                justifyContent: "space-between",
                alignItems: "center",
                cursor: "pointer",
              }}
            >
              <button
                className="ghost"
                aria-label="返回"
                onClick={(e) => {
                  e.stopPropagation();
                  leaveDetail(sel.id);
                  setView("expanded");
                }}
                style={{
                  all: "unset",
                  cursor: "pointer",
                  width: 44,
                  height: 32,
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "center",
                  color: T.fg2,
                }}
              >
                <svg
                  aria-hidden="true"
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2.4"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                >
                  <path d="M15 6l-6 6 6 6" />
                </svg>
              </button>
              <button
                className="ghost"
                aria-label="收起"
                onClick={(e) => {
                  e.stopPropagation();
                  leaveDetail(sel.id);
                  setView("compact");
                  setKbd(false);
                }}
                style={{
                  all: "unset",
                  cursor: "pointer",
                  width: 44,
                  height: 32,
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "center",
                  color: T.fg2,
                }}
              >
                <svg
                  aria-hidden="true"
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2.4"
                  strokeLinecap="round"
                  strokeLinejoin="round"
                >
                  <path d="M6 15l6-6 6 6" />
                </svg>
              </button>
            </div>

            <div
              className="sc"
              onPointerDown={dsDown}
              onPointerMove={dsMove}
              onPointerUp={dsUp}
              onPointerCancel={dsUp}
              onClickCapture={dsClickCapture}
              style={{ height: h - 36, boxSizing: "border-box" }}
            >
              <div ref={contentRef} style={{ paddingBottom: 22 }}>
              <div
                style={{
                  padding: "0 14px",
                  height: 34,
                  display: "flex",
                  alignItems: "center",
                  gap: 10,
                  minWidth: 0,
                }}
              >
                <span
                  style={{
                    width: 9,
                    height: 9,
                    borderRadius: "50%",
                    background: sel.color,
                    flex: "none",
                  }}
                />
                <span style={{ ...SINGLE_LINE, maxWidth: 240, fontSize: 18, fontWeight: 600 }}>
                  {sel.name}
                </span>
                <span style={{ ...SINGLE_LINE, flex: 1, fontSize: 13, color: T.fg2 }}>
                  {sel.desc}
                </span>
                <span
                  style={{
                    ...SINGLE_LINE,
                    maxWidth: 140,
                    flex: "none",
                    fontSize: 12,
                    color: sel.score === 0 ? T.wait : sel.score === 2 ? T.ok : T.fg2,
                  }}
                >
                  {sel.note}
                </span>
              </div>

              <div style={{ marginTop: 12, display: "flex", flexDirection: "column", gap: 8 }}>
                {sel.agents.map((a) => {
                  const isOpen = getOpenAgentId(sel) === a.id;
                  return (
                    <div
                      key={a.key}
                      data-sid={a.id}
                      style={{
                        background: T.card,
                        borderRadius: 22,
                        transition: "background-color .2s",
                      }}
                    >
                      <button
                        className="rowbtn"
                        onClick={() =>
                          setOpenAgentId((prev) => ({
                            ...prev,
                            [sel.id]: isOpen ? null : a.id,
                          }))
                        }
                        style={{
                          height: 52,
                          display: "flex",
                          alignItems: "center",
                          gap: 14,
                          padding: "0 16px",
                        }}
                      >
                        <span
                          className={blobClass(
                            a.mode,
                            false,
                            egg,
                            accessoryIndexForSession(a.id)
                          )}
                          style={{ background: a.color }}
                        >
                          <i />
                          <i />
                          {a.mode === "wait" && <span className="bub">!</span>}
                          {(a.mode === "uncertain" || a.mode === "disconnected") && (
                            <span className="bub">?</span>
                          )}
                          {a.mode === "sleep" && <span className="zz">z</span>}
                        </span>
                        <span
                          style={{
                            ...SINGLE_LINE,
                            flex: 1,
                            fontSize: 14,
                            color: a.mode === "sleep" ? T.fg2 : T.fg,
                          }}
                        >
                          {a.title || a.label}
                        </span>
                        {a.subs.length > 0 && (
                          <span style={{ fontSize: 12, color: T.fg2, flex: "none" }}>
                            带 {a.subs.length} 个子任务
                          </span>
                        )}
                        <span
                          style={{
                            fontSize: 11,
                            color: T.fg2,
                            fontFamily: "ui-monospace, Consolas, monospace",
                            flex: "none",
                          }}
                        >
                          {a.remote_host ? `${a.harness}@${a.remote_host}` : a.harness}
                        </span>
                        <svg
                          aria-hidden="true"
                          width="12"
                          height="12"
                          viewBox="0 0 24 24"
                          fill="none"
                          stroke={T.fg2}
                          strokeWidth="2.4"
                          strokeLinecap="round"
                          strokeLinejoin="round"
                          style={{
                            flex: "none",
                            transform: `rotate(${isOpen ? 90 : 0}deg)`,
                            transition: "transform .3s",
                          }}
                        >
                          <path d="M9 6l6 6-6 6" />
                        </svg>
                      </button>

                      {isOpen && (
                        <div
                          className="fade"
                          style={{
                            padding: "2px 16px 14px 56px",
                            display: "flex",
                            flexDirection: "column",
                            gap: 8,
                          }}
                        >
                          {a.last_message && (
                            <div
                              style={{
                                fontSize: 12.5,
                                lineHeight: "18px",
                                color: T.fg,
                                background: night ? "rgba(255,255,255,.04)" : "rgba(0,0,0,.035)",
                                borderRadius: 10,
                                padding: "7px 10px",
                                display: "-webkit-box",
                                WebkitLineClamp: 2,
                                WebkitBoxOrient: "vertical",
                                overflow: "hidden",
                                wordBreak: "break-word",
                              }}
                            >
                              {a.last_message}
                            </div>
                          )}
                          {a.traj.map((entry, j) => (
                            <div
                              key={j}
                              style={{
                                display: "flex",
                                gap: 12,
                                fontSize: 13,
                                lineHeight: "16px",
                                minWidth: 0,
                              }}
                            >
                              <span style={{ width: 30, color: T.fg2, flex: "none" }}>
                                {entry.t}
                              </span>
                              <span
                                style={{
                                  ...SINGLE_LINE,
                                  flex: 1,
                                  color: j === 0 ? T.fg : T.fg2,
                                }}
                              >
                                {entry.text}
                              </span>
                            </div>
                          ))}
                          {a.subs.map((b) => (
                            <div
                              key={b.id}
                              style={{
                                display: "flex",
                                alignItems: "center",
                                gap: 10,
                                height: 22,
                                fontSize: 12,
                                color: T.fg,
                                paddingLeft: 42,
                                minWidth: 0,
                              }}
                            >
                              <span
                                className={blobClass(b.mode, true, egg)}
                                style={{ background: b.color }}
                              >
                                <i />
                                <i />
                              </span>
                              <span style={{ ...SINGLE_LINE, flex: 1 }}>{b.label}</span>
                              <span style={{ color: T.fg2, flex: "none" }}>子任务</span>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  );
                })}

                {sel.agents.length === 0 && (
                  <div
                    style={{
                      background: T.card,
                      borderRadius: 22,
                      height: 52,
                      display: "flex",
                      alignItems: "center",
                      padding: "0 16px",
                      fontSize: 13,
                      color: T.fg2,
                    }}
                  >
                    现在没有 agent 在这个项目里
                  </div>
                )}

                <div style={{ background: T.card, borderRadius: 22, padding: "12px 14px 8px" }}>
                  <div style={{ fontSize: 12, lineHeight: "20px", color: T.fg2 }}>
                    这个项目的 todo
                  </div>
                  {sel.todos.map(renderTodoRow)}
                  <label style={{ display: "flex", alignItems: "center", height: 32 }}>
                    <span
                      aria-hidden="true"
                      style={{ width: 26, color: T.fg2, fontSize: 15, flex: "none" }}
                    >
                      +
                    </span>
                    <input
                      aria-label="给这个项目记一笔"
                      value={drafts[sel.id] ?? ""}
                      onChange={(e) =>
                        setDrafts((prev) => ({ ...prev, [sel.id]: e.target.value }))
                      }
                      onKeyDown={(e) => {
                        if (e.key === "Enter") handleAddTodo(sel.id, drafts[sel.id] ?? "");
                      }}
                      placeholder="记一笔，回车"
                      style={{ all: "unset", flex: 1, fontSize: 13, color: T.fg }}
                    />
                  </label>
                </div>
              </div>

              <div
                style={{
                  marginTop: 14,
                  padding: "0 14px",
                  display: "flex",
                  alignItems: "center",
                  gap: 12,
                }}
              >
                <span
                  style={{
                    flex: 1,
                    fontSize: 12,
                    color: T.fg2,
                    fontFamily: "ui-monospace, Consolas, monospace",
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                  }}
                >
                  {sel.display_path}
                </span>
                <button
                  onClick={() => {
                    const sid = getOpenAgentId(sel);
                    void handleGo(sel.id, sid);
                  }}
                  style={{
                    all: "unset",
                    cursor: "pointer",
                    background: T.btnBg,
                    color: T.btnFg,
                    fontSize: 13,
                    fontWeight: 600,
                    padding: "0 20px",
                    height: 36,
                    borderRadius: 18,
                    display: "flex",
                    alignItems: "center",
                    flex: "none",
                  }}
                >
                  前往
                </button>
              </div>
              </div>
            </div>
          </div>
        )}

        {/* Drag-to-delete trash pill */}
        {dragActive && (
          <div
            style={{
              position: "absolute",
              left: 0,
              right: 0,
              bottom: 16,
              display: "flex",
              justifyContent: "center",
              pointerEvents: "none",
              zIndex: 3,
            }}
          >
            <div
              className="fade"
              onDragOver={(e) => {
                e.preventDefault();
                if (dragOverKey !== "trash") setDragOverKey("trash");
              }}
              onDragLeave={() => {
                if (dragOverKey === "trash") setDragOverKey(null);
              }}
              onDrop={(e) => {
                e.preventDefault();
                if (draggingId) {
                  void api.deleteTodo(draggingId);
                  setDraggingId(null);
                  setDragOverKey(null);
                }
              }}
              style={{
                pointerEvents: "auto",
                height: 40,
                padding: "0 20px",
                borderRadius: 20,
                display: "flex",
                alignItems: "center",
                gap: 8,
                fontSize: 13,
                background:
                  dragOverKey === "trash" ? "#FF453A" : night ? "#3A3A3C" : "#E5E5EA",
                color: dragOverKey === "trash" ? "#FFFFFF" : T.fg,
                transition: "background-color .2s, color .2s",
              }}
            >
              <svg
                aria-hidden="true"
                width="15"
                height="15"
                viewBox="0 0 24 24"
                fill="none"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              >
                <path d="M4 7h16M10 11v6M14 11v6M5 7l1 12a2 2 0 0 0 2 2h8a2 2 0 0 0 2-2l1-12M9 7V4h6v3" />
              </svg>
              拖到这里删除
            </div>
          </div>
        )}
      </div>

      {/* Right-click context menu */}
      {menu && (
        <div
          onClick={(e) => e.stopPropagation()}
          style={{
            position: "absolute",
            left: menu.x,
            top: menu.y,
            zIndex: 10,
            width: 210,
            boxSizing: "border-box",
            background: M.bg,
            border: `0.5px solid ${M.line}`,
            borderRadius: 10,
            padding: 5,
            boxShadow: "0 10px 30px rgba(0,0,0,.28)",
            fontSize: 13,
            color: M.fg,
          }}
        >
          {menuProj && !menu.renaming && (
            <>
              <button
                className="mi"
                onClick={() => setMenu((cur) => (cur ? { ...cur, renaming: true } : null))}
                style={{ color: M.fg }}
              >
                改名…
              </button>
              <div style={{ display: "flex", gap: 2, padding: "4px 6px" }}>
                {PROJECT_COLORS.map((c) => {
                  const cur = menuProj.color === c;
                  return (
                    <button
                      key={c}
                      aria-label="换成这个颜色"
                      onClick={() => {
                        void api.recolorProject(menuProj.id, c);
                        setMenu(null);
                      }}
                      style={{
                        all: "unset",
                        cursor: "pointer",
                        width: 26,
                        height: 26,
                        display: "flex",
                        alignItems: "center",
                        justifyContent: "center",
                      }}
                    >
                      <span
                        style={{
                          width: 12,
                          height: 12,
                          borderRadius: "50%",
                          background: c,
                          boxShadow: cur ? `0 0 0 2px ${M.bg}, 0 0 0 3.5px ${c}` : "none",
                        }}
                      />
                    </button>
                  );
                })}
              </div>
              <div style={{ height: 0.5, background: M.line, margin: "4px 8px" }} />
              <button
                className="mi"
                onClick={() => {
                  void api.removeProject(menuProj.id);
                  setMenu(null);
                  if (view === "detail" && selId === menuProj.id) setView("expanded");
                }}
                style={{ color: "#FF453A" }}
              >
                移出灵动岛
              </button>
            </>
          )}

          {menuProj && menu.renaming && (
            <div style={{ padding: "6px 8px" }}>
              <input
                aria-label="新名字"
                autoFocus
                value={renameText}
                onChange={(e) => setRenameText(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape") {
                    setMenu(null);
                    return;
                  }
                  if (e.key === "Enter") {
                    const t = renameText.trim();
                    if (t) void api.renameProject(menuProj.id, t);
                    setMenu(null);
                  }
                }}
                style={{
                  all: "unset",
                  boxSizing: "border-box",
                  width: "100%",
                  height: 28,
                  padding: "0 8px",
                  borderRadius: 6,
                  background: M.field,
                  color: M.fg,
                  fontSize: 13,
                }}
              />
              <div style={{ fontSize: 11, color: M.fg2, marginTop: 6 }}>回车保存，Esc 取消</div>
            </div>
          )}

          {menu.kind === "island" && (
            <>
              <button
                className="mi"
                onClick={() => {
                  setLocalTheme(night ? "day" : "night");
                  void api.toggleTheme();
                  setMenu(null);
                }}
                style={{ color: M.fg }}
              >
                {night ? "切换到白天" : "切换到夜间"}
              </button>
              <div style={{ height: 0.5, background: M.line, margin: "4px 8px" }} />
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  padding: "5px 10px",
                  color: M.fg2,
                }}
              >
                <span>随时展开</span>
                <span>{snap.prefs.shortcut || "Ctrl+Alt+Space"}</span>
              </div>
              <div
                style={{
                  display: "flex",
                  justifyContent: "space-between",
                  padding: "5px 10px",
                  color: M.fg2,
                }}
              >
                <span>选择 / 前往</span>
                <span>↑ ↓ ↩</span>
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
