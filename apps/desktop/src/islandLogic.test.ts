import test from "node:test";
import assert from "node:assert/strict";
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
} from "./islandLogic.ts";
import type { AgentView, ProjectView } from "./types.ts";

function makeAgent(id: string, mode: AgentView["mode"] = "hop"): AgentView {
  return {
    id,
    key: `claude:${id}`,
    harness: "claude",
    color: "#E8906B",
    mode,
    short: id,
    label: id,
    leaving: false,
    traj: [],
    subs: [],
    terminal: { kind: "unknown" },
    source: "hook",
  };
}

function makeProject(id: string, agents: AgentView[] = []): ProjectView {
  return {
    id,
    name: id,
    desc: "",
    color: "#64D2FF",
    path: `C:/work/${id}`,
    display_path: `C:/work/${id}`,
    score: 1,
    note: "",
    elapsed: "",
    agents,
    todos: [],
  };
}

test("accessoryIndexForSession is deterministic, in [0,4], and independent of array position", () => {
  const sessions = ["sess-alpha", "sess-beta", "sess-gamma", "codex-019d", "agy-cc41204b"];
  for (const s of sessions) {
    const a = accessoryIndexForSession(s);
    const b = accessoryIndexForSession(s);
    assert.equal(a, b);
    assert.ok(a >= 0 && a <= 4);
  }
  // Distinct IDs distribute across buckets (not constant 0)
  const buckets = new Set(
    Array.from({ length: 30 }, (_, i) => accessoryIndexForSession(`session-${i}`))
  );
  assert.ok(buckets.size >= 4, `expected distribution across buckets, got ${[...buckets]}`);
});

test("resolveOpenAgentId follows session ID across backend re-sorting and honors explicit collapse", () => {
  const a1 = makeAgent("s-1", "hop");
  const a2 = makeAgent("s-2", "wait");
  const a3 = makeAgent("s-3", "sleep");
  const p = makeProject("p1", [a1, a2, a3]);

  // Default selects waiting agent
  assert.equal(resolveOpenAgentId(p, undefined), "s-2");

  // Explicit selection stays locked to s-1 even after backend re-orders agents
  const reordered = makeProject("p1", [a3, a2, a1]);
  assert.equal(resolveOpenAgentId(reordered, "s-1"), "s-1");

  // Explicit null keeps all trajectories collapsed
  assert.equal(resolveOpenAgentId(reordered, null), null);

  // If explicitly opened session leaves, falls back gracefully to default
  const withoutS1 = makeProject("p1", [a3, a2]);
  assert.equal(resolveOpenAgentId(withoutS1, "s-1"), "s-2");
});

test("stepAgentSelection and stepProjectSelection navigate by stable ID across re-sorts", () => {
  const pA = makeProject("proj-a");
  const pB = makeProject("proj-b");
  const pC = makeProject("proj-c");

  // First ArrowDown picks first project
  const s1 = stepProjectSelection([pA, pB, pC], null, false, 1);
  assert.equal(s1, "proj-a");
  const s2 = stepProjectSelection([pA, pB, pC], s1, true, 1);
  assert.equal(s2, "proj-b");

  // Backend re-sorts: proj-b moves to index 0; selection stays on proj-b!
  assert.equal(resolveSelectedProjectId([pB, pC, pA], s2), "proj-b");
  // Next ArrowDown from proj-b (now index 0) moves to proj-c (index 1), not jumping wildly
  assert.equal(stepProjectSelection([pB, pC, pA], s2, true, 1), "proj-c");

  // Agent stepping
  const agents = [makeAgent("a1"), makeAgent("a2"), makeAgent("a3")];
  assert.equal(stepAgentSelection(agents, "a1", 1), "a2");
  assert.equal(stepAgentSelection(agents, "a2", -1), "a1");
  assert.equal(stepAgentSelection(agents, null, -1), "a3");
});

test("shouldDeferWindowShrink shrinks immediately after context menu closes, defers on collapse animation", () => {
  // Closing context menu in compact view -> shell dimensions unchanged -> immediate shrink!
  const afterMenuClose = shouldDeferWindowShrink(
    { view: "compact", shellW: 370, shellH: 34, hasMenu: true },
    { view: "compact", shellW: 370, shellH: 34, hasMenu: false }
  );
  assert.equal(afterMenuClose.defer, false);
  assert.deepEqual(afterMenuClose.waitProps, []);

  // Collapsing expanded -> compact -> both width and height shrink -> wait for transitionend!
  const collapseExpanded = shouldDeferWindowShrink(
    { view: "expanded", shellW: 600, shellH: 360, hasMenu: false },
    { view: "compact", shellW: 370, shellH: 34, hasMenu: false }
  );
  assert.equal(collapseExpanded.defer, true);
  assert.deepEqual(collapseExpanded.waitProps, ["width", "height"]);

  // Collapsing alert banner (480x78 -> 370x34) -> defers until transitionend
  const collapseAlert = shouldDeferWindowShrink(
    { view: "compact", shellW: 480, shellH: 78, hasMenu: false },
    { view: "compact", shellW: 370, shellH: 34, hasMenu: false }
  );
  assert.equal(collapseAlert.defer, true);
  assert.deepEqual(collapseAlert.waitProps, ["width", "height"]);

  // Expanding compact -> expanded -> immediate window resize so animation has room!
  const expand = shouldDeferWindowShrink(
    { view: "compact", shellW: 370, shellH: 34, hasMenu: false },
    { view: "expanded", shellW: 600, shellH: 360, hasMenu: false }
  );
  assert.equal(expand.defer, false);
});

test("formatDoctorFailureMeta never emits hardcoded demo defaults", () => {
  assert.equal(formatDoctorFailureMeta(null, null), null);
  assert.equal(formatDoctorFailureMeta(undefined, undefined), null);
  assert.equal(formatDoctorFailureMeta("", 0), null);
  assert.equal(
    formatDoctorFailureMeta("C:/Users/demo/.claude/settings.json", 4),
    "C:/Users/demo/.claude/settings.json · island doctor 第 4 步"
  );
  assert.equal(formatDoctorFailureMeta(null, 5), "island doctor 第 5 步");
  assert.equal(
    formatDoctorFailureMeta("C:/Users/demo/.agent-island/daemon.port", null),
    "C:/Users/demo/.agent-island/daemon.port"
  );
});

test("clampExpandedHeight clamps real DOM content height + header into [220, 640]", () => {
  assert.equal(clampExpandedHeight(50), 220);
  assert.equal(clampExpandedHeight(260), 296);
  assert.equal(clampExpandedHeight(900), 640);
  assert.equal(clampExpandedHeight(0), 220);
});

test("expandedAgentRowText prefers conversation title and falls back to status short phrase", () => {
  assert.equal(
    expandedAgentRowText({ title: "重构渲染管线", short: "本轮完成" }),
    "重构渲染管线"
  );
  assert.equal(
    expandedAgentRowText({ title: "   ", short: "本轮完成" }),
    "本轮完成"
  );
  assert.equal(
    expandedAgentRowText({ title: null, short: "这一轮做完了" }),
    "这一轮做完了"
  );
});
