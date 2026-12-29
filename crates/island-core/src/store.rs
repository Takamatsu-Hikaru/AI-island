use crate::adapters::{clean_display_text, clip_text, is_harness_drifted};
use crate::model::*;
use crate::paths::{display_path, infer_project_desc, infer_project_name, is_same_or_subpath, normalize_path_key, to_wsl_path};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MAX_TRAJ_ENTRIES: usize = 12;
const MAX_UNBOUND_SESSIONS: usize = 200;
const UNBOUND_SESSION_TTL_HOURS: i64 = 24;
const STALE_ACTIVE_SECONDS: i64 = 600; // 10 min with no events -> uncertain (computed on demand in snapshot)
/// A recovered/hydrated conversation that finished longer ago than this is history, not "可以收了".
const DONE_MAX_AGE_HOURS: i64 = 2;
/// A recovered/hydrated conversation with no events for longer than this is not current in any state.
const RECOVERED_ANY_MAX_AGE_HOURS: i64 = 24;

/// Whether a session restored from native files (startup recovery or bind-time hydration) is
/// "current" enough to show on the island.
fn is_current_session(s: &AgentSession, now: DateTime<Utc>) -> bool {
    if s.updated_at < now - Duration::hours(RECOVERED_ANY_MAX_AGE_HOURS) {
        return false;
    }
    !expired(s, now)
}

fn expired(s: &AgentSession, now: DateTime<Utc>) -> bool {
    s.mode == AgentMode::Sleep && !has_wait(s)
        && s.updated_at <= now - Duration::hours(DONE_MAX_AGE_HOURS)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct RegistryFile {
    projects: Vec<Project>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct TodosFile {
    todos: Vec<TodoItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct BindingsFile {
    bindings: Vec<SessionBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionStateFile {
    #[serde(default)]
    gone: HashMap<String, DateTime<Utc>>,
    #[serde(default)]
    exec_parents: HashMap<String, String>,
}

pub struct IslandStore {
    home: PathBuf,
    daemon_port: u16,
    projects: Vec<Project>,
    bindings: Vec<SessionBinding>,
    sessions: HashMap<String, AgentSession>,
    unbound_sessions: HashMap<String, AgentSession>,
    gone_sessions: HashMap<String, DateTime<Utc>>,
    exec_parents: HashMap<String, String>,
    display_paths: HashMap<String, String>,
    // A project can opt in to quiet directory segments without changing the registry.
    quiet_dirs: HashMap<String, Vec<String>>,
    codex_meta: HashMap<String, crate::adapters::codex::CodexSessionMeta>,
    pending_titles: HashMap<String, (String, u8)>,
    todos: Vec<TodoItem>,
    prefs: Prefs,
    alert: Option<AlertBanner>,
    join: Option<JoinBanner>,
    fresh_project_id: Option<String>,
    harness_colors: HashMap<String, String>,
    next_fallback_color: usize,
    expiry: tokio::sync::watch::Sender<Option<DateTime<Utc>>>,
    event_log: Option<fs::File>,
}

impl IslandStore {
    pub fn load(home: PathBuf, daemon_port: u16) -> Result<Self> {
        fs::create_dir_all(&home).with_context(|| format!("create island home {}", home.display()))?;

        let registry: RegistryFile = read_json_or_default(&home.join("registry.json"))?;
        let todos_file: TodosFile = read_json_or_default(&home.join("todos.json"))?;
        let prefs: Prefs = read_json_or_default(&home.join("prefs.json"))?;
        let bindings = read_bindings_file(&home.join("bindings.json"))?;
        let mut state_file: SessionStateFile =
            read_json_or_default(&home.join("session_state.json"))?;
        let gone_cutoff = Utc::now() - Duration::days(7);
        state_file.gone.retain(|_, ts| *ts >= gone_cutoff);

        let mut store = Self {
            display_paths: HashMap::new(),
            quiet_dirs: read_json_or_default(&home.join("quiet-dirs.json"))?,
            codex_meta: HashMap::new(),
            home,
            daemon_port,
            projects: registry.projects,
            bindings,
            sessions: HashMap::new(),
            unbound_sessions: HashMap::new(),
            gone_sessions: state_file.gone,
            exec_parents: state_file.exec_parents,
            pending_titles: HashMap::new(),
            todos: todos_file.todos,
            prefs,
            alert: None,
            join: None,
            fresh_project_id: None,
            harness_colors: HashMap::new(),
            next_fallback_color: 0,
            expiry: tokio::sync::watch::channel(None).0,
            event_log: None,
        };

        store.prune_old_done_todos(Utc::now());
        // Native harness session files are the single source of truth for crash/restart recovery;
        // do NOT replay `events.jsonl` on boot (avoids resurrecting stale/legacy labels).
        Ok(store)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn daemon_port(&self) -> u16 {
        self.daemon_port
    }

    pub fn projects(&self) -> &[Project] {
        &self.projects
    }

    pub fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    pub fn todos(&self) -> &[TodoItem] {
        &self.todos
    }

    pub fn bindings(&self) -> &[SessionBinding] {
        &self.bindings
    }

    fn resolve_harness_color(&mut self, harness: &str) -> String {
        Self::color_for(&mut self.harness_colors, &mut self.next_fallback_color, harness)
    }

    fn color_for(colors: &mut HashMap<String, String>, next: &mut usize, harness: &str) -> String {
        if let Some(color) = colors.get(harness) {
            return color.clone();
        }
        let key = harness.to_ascii_lowercase();
        colors.entry(key.clone()).or_insert_with(|| {
            known_harness_color(&key).unwrap_or_else(|| {
                let color = FALLBACK_HARNESS_COLORS[*next % FALLBACK_HARNESS_COLORS.len()];
                *next += 1;
                color
            }).to_owned()
        }).clone()
    }

    fn pick_unused_project_color(&self) -> String {
        let used: HashSet<&str> = self.projects.iter().map(|p| p.color.as_str()).collect();
        for &c in PROJECT_COLORS {
            if !used.contains(c) {
                return c.to_string();
            }
        }
        PROJECT_COLORS[self.projects.len() % PROJECT_COLORS.len()].to_string()
    }

    /// Register a project (idempotent by normalized path).
    pub fn register_project(&mut self, req: RegisterProjectRequest) -> Result<(Project, bool)> {
        let path_obj = PathBuf::from(&req.path);
        let canonical = fs::canonicalize(&path_obj).unwrap_or(path_obj);
        let cleaned_path = strip_unc_prefix(&canonical.to_string_lossy());
        let norm = normalize_path_key(&cleaned_path);

        if let Some(existing) = self
            .projects
            .iter_mut()
            .find(|p| normalize_path_key(&p.path) == norm)
        {
            if let Some(name) = req.name.filter(|s| !s.trim().is_empty()) {
                existing.name = name.trim().to_string();
            }
            if let Some(desc) = req.desc.filter(|s| !s.trim().is_empty()) {
                existing.desc = desc.trim().to_string();
            }
            if let Some(color) = req.color.filter(|s| !s.trim().is_empty()) {
                existing.color = color.trim().to_string();
            }
            let cloned = existing.clone();
            self.save_registry()?;
            return Ok((cloned, false));
        }

        let name = req
            .name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| infer_project_name(&canonical));
        let desc = req
            .desc
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| infer_project_desc(&canonical));
        let color = req
            .color
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.pick_unused_project_color());

        let base_id = slugify(&name);
        let mut id = base_id.clone();
        let mut suffix = 2;
        while self.projects.iter().any(|p| p.id == id) {
            id = format!("{}-{}", base_id, suffix);
            suffix += 1;
        }

        let project = Project {
            id: id.clone(),
            name,
            desc,
            color,
            path: cleaned_path.clone(),
            wsl_path: to_wsl_path(&cleaned_path),
            registered_at: Utc::now(),
        };
        self.projects.push(project.clone());
        self.fresh_project_id = Some(id);
        self.save_registry()?;
        Ok((project, true))
    }

    pub fn rename_project(&mut self, id: &str, new_name: &str) -> Result<bool> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == id) {
            p.name = trimmed.to_string();
            self.save_registry()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn recolor_project(&mut self, id: &str, color: &str) -> Result<bool> {
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == id) {
            p.color = color.trim().to_string();
            self.save_registry()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn remove_project(&mut self, id_or_path: &str) -> Result<bool> {
        let norm = normalize_path_key(id_or_path);
        let before = self.projects.len();
        let mut removed_ids = HashSet::new();
        self.projects.retain(|p| {
            let hit = p.id == id_or_path || normalize_path_key(&p.path) == norm;
            if hit {
                removed_ids.insert(p.id.clone());
            }
            !hit
        });
        if self.projects.len() != before {
            self.display_paths.retain(|id, _| !removed_ids.contains(id));
            self.sessions.retain(|_, s| !removed_ids.contains(&s.project_id));
            let bindings_before = self.bindings.len();
            self.bindings.retain(|b| !removed_ids.contains(&b.project_id));
            // Keep user todos, just unassign them to loose so nothing is lost unexpectedly!
            for t in &mut self.todos {
                if let Some(pid) = &t.project_id {
                    if removed_ids.contains(pid) {
                        t.project_id = None;
                    }
                }
            }
            if let Some(a) = &self.alert {
                if removed_ids.contains(&a.project_id) {
                    self.alert = None;
                }
            }
            self.save_registry()?;
            self.save_todos()?;
            if self.bindings.len() != bindings_before {
                self.save_bindings()?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Find the most specific registered project matching a cwd path (handles nested repos & WSL paths).
    pub fn match_project_for_cwd(&self, cwd: &str) -> Option<&Project> {
        self.projects
            .iter()
            .filter(|p| is_same_or_subpath(&p.path, cwd))
            .max_by_key(|p| normalize_path_key(&p.path).len())
    }

    fn find_binding(&self, harness: &str, session_id: &str) -> Option<&SessionBinding> {
        if session_id.is_empty() {
            return None;
        }
        let norm_h = normalize_harness(harness);
        self.bindings
            .iter()
            .find(|b| b.session_id == session_id && normalize_harness(&b.harness) == norm_h)
            .or_else(|| self.bindings.iter().find(|b| b.session_id == session_id))
    }

    /// Resolve a project by ID, normalized path, or case-insensitive name.
    pub fn find_project(&self, id_or_path_or_name: &str) -> Option<&Project> {
        let trimmed = id_or_path_or_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(p) = self.projects.iter().find(|p| p.id == trimmed) {
            return Some(p);
        }
        let norm = normalize_path_key(trimmed);
        if let Some(p) = self
            .projects
            .iter()
            .find(|p| normalize_path_key(&p.path) == norm)
        {
            return Some(p);
        }
        let lower = trimmed.to_ascii_lowercase();
        self.projects
            .iter()
            .find(|p| p.id.to_ascii_lowercase() == lower || p.name.to_ascii_lowercase() == lower)
    }

    /// Bind a conversation, registering a new local directory if needed.
    /// Immediately promotes the session from the unbound pool (or re-homes from another project) so it shows up at once.
    pub fn bind_session(&mut self, req: BindSessionRequest) -> Result<BindSessionResult> {
        let sid = req.session_id.trim().to_string();
        if sid.is_empty() {
            anyhow::bail!("session_id is required");
        }
        let harness = normalize_harness(&req.harness);
        let title_clean = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // IDs are unique. A display name can be shared by several repositories.
        let target = req.project.trim();
        if !self.projects.iter().any(|p| p.id == target)
            && self.projects.iter().filter(|p| p.name.eq_ignore_ascii_case(target)).count() > 1
        {
            anyhow::bail!("项目名有多个匹配，请指定项目 ID 或完整路径");
        }
        // Resolve or auto-register project
        let (project, project_created) = if let Some(existing) = self.find_project(&req.project) {
            (existing.clone(), false)
        } else {
            let p = PathBuf::from(&req.project);
            let looks_like_path = req.project.contains('\\')
                || req.project.contains('/')
                || req.project.contains(':')
                || req.project == "."
                || p.exists();
            if looks_like_path && p.is_dir() {
                self.register_project(RegisterProjectRequest {
                    path: req.project.clone(),
                    name: None,
                    desc: None,
                    color: None,
                    harness: Some(harness.clone()),
                })?
            } else {
                anyhow::bail!("project '{}' not found (pass a registered project id or a valid directory path)", req.project);
            }
        };

        let now = Utc::now();
        let existing_title = self
            .find_binding(&harness, &sid)
            .map(|b| b.title.clone())
            .unwrap_or_default();
        let final_title = title_clean.clone().unwrap_or(existing_title);

        let mut binding = SessionBinding {
            harness: harness.clone(),
            session_id: sid.clone(),
            project_id: project.id.clone(),
            title: final_title.clone(),
            bound_at: now,
        };

        // Upsert binding
        if let Some(pos) = self.bindings.iter().position(|b| {
            b.session_id == sid && (normalize_harness(&b.harness) == harness || b.harness.is_empty())
        }) {
            if self.bindings[pos].project_id == binding.project_id && self.bindings[pos].title == binding.title {
                binding = self.bindings[pos].clone();
            } else {
                self.bindings[pos] = binding.clone();
                self.save_bindings()?;
            }
        } else {
            self.bindings.push(binding.clone());
            self.save_bindings()?;
        }
        let _ = self.resolve_harness_color(&harness);

        let target_key = format!("{}:{}", project.id, sid);
        let mut promoted = false;

        // 1. Check if session already exists in unbound pool -> promote immediately!
        let unbound_key = self
            .unbound_sessions
            .iter()
            .find(|(_, s)| s.id == sid && normalize_harness(&s.harness) == harness)
            .or_else(|| self.unbound_sessions.iter().find(|(_, s)| s.id == sid))
            .map(|(k, _)| k.clone());

        if let Some(uk) = unbound_key {
            let current = self
                .unbound_sessions
                .get(&uk)
                .map(|s| is_current_session(s, Utc::now()))
                .unwrap_or(false);
            // A long-finished pooled conversation is history: keep the binding, don't show it.
            let taken = self.unbound_sessions.remove(&uk).filter(|_| current);
            if let Some(mut sess) = taken {
                sess.project_id = project.id.clone();
                if !final_title.is_empty() {
                    sess.title = Some(final_title.clone());
                    sess.title_priority = TITLE_PRIORITY_BIND;
                }
                self.sessions.insert(target_key.clone(), sess);
                promoted = true;
            }
        }

        // 2. Or if session already existed under another project -> re-home it!
        let old_key = self
            .sessions
            .iter()
            .find(|(k, s)| *k != &target_key && s.id == sid)
            .map(|(k, _)| k.clone());
        if let Some(ok) = old_key {
            if let Some(mut sess) = self.sessions.remove(&ok) {
                sess.project_id = project.id.clone();
                if !final_title.is_empty() {
                    sess.title = Some(final_title.clone());
                    sess.title_priority = TITLE_PRIORITY_BIND;
                }
                self.sessions.insert(target_key.clone(), sess);
                promoted = true;
            }
        }

        // 3. If already in target project, update its title and clear any retired flag
        if let Some(sess) = self.sessions.get_mut(&target_key) {
            if !final_title.is_empty() {
                sess.title = Some(final_title);
                sess.title_priority = TITLE_PRIORITY_BIND;
            }
            sess.gone = false;
            sess.leaving = false;
        }
        if self.gone_sessions.remove(&target_key).is_some() {
            let _ = self.save_session_state();
        }

        Ok(BindSessionResult {
            binding,
            project,
            project_created,
            promoted,
        })
    }

    pub fn has_session_key(&self, key: &str) -> bool {
        self.sessions.contains_key(key)
    }

    /// Bind a session and, if it wasn't in the live unbound pool or already visible, immediately
    /// hydrate its current state (title, last_message, mode) from the harness's native session files.
    pub fn bind_session_with_user_home(
        &mut self,
        req: BindSessionRequest,
        user_home: Option<&Path>,
    ) -> Result<BindSessionResult> {
        let mut res = self.bind_session(req)?;
        let target_key = format!("{}:{}", res.project.id, res.binding.session_id);
        if !res.promoted && !self.sessions.contains_key(&target_key) {
            if let Some(uh) = user_home {
                let events = hydrate_session_from_native_files(
                    uh,
                    &res.binding.harness,
                    &res.binding.session_id,
                );
                if self.apply_hydrated_bound_events(&target_key, events) {
                    res.promoted = true;
                }
            }
        }
        Ok(res)
    }

    /// Apply pre-read native session events for a newly bound session (preserves existing alert & clears gone flag).
    pub fn apply_hydrated_bound_events(
        &mut self,
        target_key: &str,
        events: Vec<AttentionEvent>,
    ) -> bool {
        if events.is_empty() {
            return false;
        }
        let had_alert = self.alert.clone();
        for ev in events {
            self.apply_event_inner(ev, false);
        }
        self.alert = had_alert;
        let now = Utc::now();
        let current = self
            .sessions
            .get(target_key)
            .map(|s| is_current_session(s, now));
        match current {
            Some(true) => {
                if let Some(sess) = self.sessions.get_mut(target_key) {
                    sess.gone = false;
                    sess.leaving = false;
                }
                true
            }
            Some(false) => {
                // Bound a long-finished conversation: keep the binding, don't flood the island with it.
                self.sessions.remove(target_key);
                false
            }
            None => false,
        }
    }

    /// Bindings whose session is not currently held in memory, as (harness, session_id).
    /// Used on startup to restore bound conversations that the generic recent-file scan missed.
    pub fn missing_bound_sessions(&self) -> Vec<(String, String)> {
        self.bindings
            .iter()
            .filter(|b| {
                !self
                    .sessions
                    .contains_key(&format!("{}:{}", b.project_id, b.session_id))
            })
            .map(|b| (b.harness.clone(), b.session_id.clone()))
            .collect()
    }

    /// Remove a session binding and detach any active session back to the unbound pool.
    pub fn unbind_session(&mut self, session_id: &str, harness: Option<&str>) -> Result<bool> {
        let sid = session_id.trim();
        let norm_h = harness.map(normalize_harness);
        let before = self.bindings.len();
        self.bindings.retain(|b| {
            let sid_match = b.session_id == sid;
            let harness_match = norm_h
                .as_deref()
                .map(|h| normalize_harness(&b.harness) == h)
                .unwrap_or(true);
            !(sid_match && harness_match)
        });
        let removed = self.bindings.len() != before;
        if removed {
            self.save_bindings()?;
        }

        // Move matching bound session(s) back to unbound pool so they disappear from the project immediately
        let matching_keys: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.id == sid
                    && norm_h
                        .as_deref()
                        .map(|h| normalize_harness(&s.harness) == h)
                        .unwrap_or(true)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in matching_keys {
            if let Some(mut sess) = self.sessions.remove(&key) {
                if let Some(a) = &self.alert {
                    if a.project_id == sess.project_id && a.session_id == sess.id {
                        self.alert = None;
                    }
                }
                sess.project_id.clear();
                let ukey = format!("{}:{}", normalize_harness(&sess.harness), sess.id);
                self.unbound_sessions.insert(ukey, sess);
            }
        }
        self.prune_unbound_pool(Utc::now());

        Ok(removed)
    }

    /// Update the "what this conversation is doing" one-line title for a session (bound or unbound).
    pub fn update_session_title(
        &mut self,
        session_id: &str,
        harness: Option<&str>,
        title: &str,
    ) -> Result<bool> {
        let sid = session_id.trim();
        let clean = title.trim();
        if sid.is_empty() || clean.is_empty() {
            return Ok(false);
        }
        let norm_h = harness.map(normalize_harness);
        let mut updated = false;

        let mut bindings_changed = false;
        for b in &mut self.bindings {
            if b.session_id == sid
                && norm_h
                    .as_deref()
                    .map(|h| normalize_harness(&b.harness) == h)
                    .unwrap_or(true)
            {
                b.title = clean.to_string();
                bindings_changed = true;
                updated = true;
            }
        }
        if bindings_changed {
            self.save_bindings()?;
        }

        for s in self.sessions.values_mut() {
            if s.id == sid
                && norm_h
                    .as_deref()
                    .map(|h| normalize_harness(&s.harness) == h)
                    .unwrap_or(true)
            {
                s.title = Some(clean.to_string());
                s.title_priority = TITLE_PRIORITY_BIND;
                updated = true;
            }
        }
        for s in self.unbound_sessions.values_mut() {
            if s.id == sid
                && norm_h
                    .as_deref()
                    .map(|h| normalize_harness(&s.harness) == h)
                    .unwrap_or(true)
            {
                s.title = Some(clean.to_string());
                s.title_priority = TITLE_PRIORITY_BIND;
                updated = true;
            }
        }
        Ok(updated)
    }

    /// List all sessions seen in the last 24 hours (both bound/attributed and unbound).
    pub fn list_sessions(&mut self, now: DateTime<Utc>) -> Vec<SessionSummary> {
        self.prune_unbound_pool(now);
        let cutoff = now - Duration::hours(UNBOUND_SESSION_TTL_HOURS);
        let proj_names: HashMap<&str, &str> = self
            .projects
            .iter()
            .map(|p| (p.id.as_str(), p.name.as_str()))
            .collect();

        let mut out = Vec::new();
        for s in self.sessions.values() {
            if s.updated_at < cutoff {
                continue;
            }
            let title = s
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| s.label.clone());
            out.push(SessionSummary {
                harness: s.harness.clone(),
                session_id: s.id.clone(),
                title,
                cwd: s.cwd.clone().or_else(|| s.terminal.cwd.clone()),
                mode: s.mode,
                project_id: Some(s.project_id.clone()),
                project_name: proj_names.get(s.project_id.as_str()).map(|v| (*v).to_string()),
                updated_at: s.updated_at,
                gone: s.gone,
            });
        }
        for s in self.unbound_sessions.values() {
            if s.updated_at < cutoff {
                continue;
            }
            let title = s
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| s.label.clone());
            out.push(SessionSummary {
                harness: s.harness.clone(),
                session_id: s.id.clone(),
                title,
                cwd: s.cwd.clone().or_else(|| s.terminal.cwd.clone()),
                mode: s.mode,
                project_id: None,
                project_name: None,
                updated_at: s.updated_at,
                gone: s.gone,
            });
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    fn prune_unbound_pool(&mut self, now: DateTime<Utc>) {
        let cutoff = now - Duration::hours(UNBOUND_SESSION_TTL_HOURS);
        self.unbound_sessions.retain(|_, s| s.updated_at >= cutoff);
        if self.unbound_sessions.len() > MAX_UNBOUND_SESSIONS {
            let mut order: Vec<(String, DateTime<Utc>)> = self
                .unbound_sessions
                .iter()
                .map(|(k, s)| (k.clone(), s.updated_at))
                .collect();
            order.sort_by(|a, b| a.1.cmp(&b.1)); // oldest first
            let drop_n = self.unbound_sessions.len() - MAX_UNBOUND_SESSIONS;
            for (k, _) in order.into_iter().take(drop_n) {
                self.unbound_sessions.remove(&k);
            }
        }
    }

    fn resolve_project_for_event(&self, harness: &str, sid: &str, ev: &AttentionEvent) -> Option<(String, Option<String>)> {
        // 1. Binding table (highest precedence!)
        if let Some(b) = self.find_binding(harness, sid) {
            if self.projects.iter().any(|p| p.id == b.project_id) {
                let title = if b.title.trim().is_empty() {
                    None
                } else {
                    Some(b.title.clone())
                };
                return Some((b.project_id.clone(), title));
            }
        }
        // 2. Explicit project_id
        if let Some(pid) = &ev.project_id {
            if self.projects.iter().any(|p| &p.id == pid) {
                return Some((pid.clone(), None));
            }
        }
        // 3. cwd longest-prefix match
        if let Some(cwd) = &ev.cwd {
            if let Some(p) = self.match_project_for_cwd(cwd) {
                return Some((p.id.clone(), None));
            }
        }
        None
    }

    pub(crate) fn knows_codex(&self, sid: &str) -> bool {
        self.codex_meta.contains_key(sid)
    }

    /// A file header may arrive after notify. Retract only a speculative completion,
    /// never a user binding, explicit report or outstanding request.
    pub(crate) fn note_codex_meta(&mut self, meta: crate::adapters::codex::CodexSessionMeta) -> bool {
        let sid = &meta.session_id;
        let mut removed = false;
        if (meta.is_exec || meta.is_guardian || meta.parent_thread_id.is_some())
            && self.find_binding("codex", sid).is_none()
        {
            self.sessions.retain(|_, s| {
                let retract = s.id == *sid && s.harness == "codex" && s.source == "hook"
                    && s.mode == AgentMode::Sleep;
                removed |= retract;
                !retract
            });
        }
        self.codex_meta.insert(sid.clone(), meta);
        removed
    }

    fn quiet_path(&self, project: &str, cwd: Option<&str>) -> bool {
        let (Some(names), Some(path)) = (self.quiet_dirs.get(project), cwd) else {
            return false;
        };
        normalize_path_key(path).split('/').any(|part| {
            !part.is_empty() && names.iter().any(|name| part.eq_ignore_ascii_case(name))
        })
    }

    /// Batch work lives in the same bounded pool as other discoverable sessions.
    /// An outstanding wait is the sole temporary exception.
    fn park_batch(&mut self, key: &str, ev: AttentionEvent, harness: String) -> bool {
        let removed = self.sessions.remove(key).is_some();
        if removed && self.alert.as_ref().is_some_and(|a| a.session_id == ev.session_id) {
            self.alert = None;
        }
        self.ingest_unbound_event(ev, harness);
        removed
    }

    /// Ingest an inbound AttentionEvent. Returns true if it matched a registered project and mutated state.
    pub fn apply_event(&mut self, ev: AttentionEvent) -> bool {
        self.apply_event_inner(ev, true)
    }

    fn apply_event_inner(&mut self, mut ev: AttentionEvent, persist_log: bool) -> bool {
        let harness = normalize_harness(&ev.harness);
        let sid_raw = ev.session_id.clone();

        let manual = matches!(ev.source.as_deref(), Some("cli" | "remote"))
            || ev.remote_host.is_some() || ev.project_id.is_some();
        if harness == "codex" && !manual && ev.source.as_deref() == Some("hook") {
            if let Some(meta) = self.codex_meta.get(&sid_raw) {
                if meta.is_guardian {
                    return false;
                }
                ev.is_executor |= meta.is_exec;
                if let Some(parent) = &meta.parent_thread_id {
                    ev.parent_session_id = Some(parent.clone());
                    ev.subagent_done = ev.mode == AgentMode::Sleep;
                }
                if ev.cwd.is_none() {
                    ev.cwd = Some(meta.cwd.clone());
                }
            }
        }

        // Persist dispatching parent relationship for `codex exec` child hooks so subsequent
        // watcher events for the same exec session continue nesting under the parent conversation.
        if ev.is_executor && !sid_raw.is_empty() {
            if let Some(parent_id) = ev.parent_session_id.as_deref().filter(|s| !s.is_empty()) {
                if self.exec_parents.get(&sid_raw).map(String::as_str) != Some(parent_id) {
                    self.exec_parents.insert(sid_raw.clone(), parent_id.to_string());
                    let _ = self.save_session_state();
                }
            }
        }

        let is_explicitly_bound = !sid_raw.is_empty() && self.find_binding(&harness, &sid_raw).is_some();

        // Reuse dispatch information even for a later notify with no inherited env.
        if harness == "codex" && !manual && self.exec_parents.contains_key(&sid_raw) {
            ev.is_executor = true;
        }
        if is_explicitly_bound || (manual && ev.is_executor) {
            ev.parent_session_id = None;
            ev.subagent_done = false;
        } else if ev.is_executor {
            ev.parent_session_id = ev.parent_session_id.filter(|id| !id.is_empty())
                .or_else(|| self.exec_parents.get(&sid_raw).cloned());
            ev.subagent_done = ev.mode == AgentMode::Sleep;
        }

        // Keep child work inside its live parent. A waiting child raises the
        // parent's visible priority without overwriting the parent's own state.
        if harness == "codex" && !is_explicitly_bound {
            if let Some(parent_id) = &ev.parent_session_id {
                if ev.metadata_only { return false; }
                let parent_key = self.sessions.iter()
                    .find(|(_, s)| &s.id == parent_id && !s.gone)
                    .map(|(key, _)| key.clone());
                if let Some(parent_key) = parent_key {
                    // A request may have arrived before the first file header.
                    // When we learn its parent, don't leave a second, stuck wait.
                    if let Some((key, row)) = self.sessions.iter()
                        .find(|(_, s)| s.id == sid_raw && s.harness == harness && s.source == "hook")
                    {
                        if row.updated_at > ev.timestamp || *key == parent_key { return false; }
                        let key = key.clone();
                        self.sessions.remove(&key);
                        if self.alert.as_ref().is_some_and(|a| a.session_id == sid_raw) {
                            self.alert = None;
                        }
                    }
                    let parent = self.sessions.get_mut(&parent_key).unwrap();
                    let was_waiting = has_wait(parent);
                    apply_subagent_update(parent, &ev, &harness);
                    if !was_waiting && has_wait(parent) {
                        self.alert = Some(AlertBanner {
                            project_id: parent.project_id.clone(),
                            session_id: parent.id.clone(),
                            triggered_at: ev.timestamp,
                        });
                    } else if !has_wait(parent) && self.alert.as_ref().is_some_and(|a| a.session_id == parent.id) {
                        self.alert = None;
                    }
                    return true;
                }
                // Orphans should never turn into ordinary top-level completions.
                ev.is_executor = true;
                ev.parent_session_id = None;
            }
        }

        let lookup_sid = ev
            .parent_session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&ev.session_id);

        let resolved = self.resolve_project_for_event(&harness, lookup_sid, &ev);

        // Record any high-priority title hint even before session has a state event
        if let Some(th) = ev.title_hint.as_deref().map(|s| clean_display_text(s, 48)).filter(|s| !s.is_empty()) {
            let sid_for_title = ev.session_id.clone();
            if !sid_for_title.is_empty() && ev.parent_session_id.is_none() {
                let entry = self.pending_titles.entry(sid_for_title).or_insert((String::new(), 0));
                if ev.title_priority >= entry.1 {
                    *entry = (th, ev.title_priority);
                }
            }
        }

        // Unattributed events are NEVER dropped: park them in the bounded in-memory unbound pool
        // so `island bind` immediately promotes their live status & title.
        let Some((project_id, bound_title)) = resolved else {
            self.ingest_unbound_event(ev, harness);
            return false;
        };

        let _ = self.resolve_harness_color(&harness);

        let sid = if ev.session_id.is_empty() {
            format!("{}-default", harness)
        } else {
            ev.session_id.clone()
        };
        let key = format!("{}:{}", project_id, sid);

        // Metadata-only events (e.g. Claude custom-title/ai-title, DSH session/title) update title/last_message without changing mode!
        if ev.metadata_only {
            if let Some(sess) = self.sessions.get_mut(&key) {
                if let Some(th) = ev.title_hint.as_deref().map(|s| clean_display_text(s, 48)).filter(|s| !s.is_empty()) {
                    if ev.title_priority >= sess.title_priority {
                        sess.title = Some(th);
                        sess.title_priority = ev.title_priority;
                    }
                }
                if let Some(lm) = ev.last_message.as_deref().map(|s| clean_display_text(s, 160)).filter(|s| !s.is_empty()) {
                    sess.last_message = Some(lm);
                }
                return true;
            }
            return false;
        }

        // Late completions must not clear a newer turn's wait or activity.
        if ev.parent_session_id.is_none() {
            if self.sessions.get(&key).is_some_and(|s| s.updated_at > ev.timestamp) {
                return false;
            }
            if !manual && !is_explicitly_bound {
                let cwd = ev.cwd.as_deref()
                    .or_else(|| ev.terminal.as_ref()?.cwd.as_deref())
                    .or_else(|| self.sessions.get(&key)?.cwd.as_deref());
                if ev.is_executor || self.quiet_path(&project_id, cwd) {
                    if self.unbound_sessions.get(&format!("{}:{}", harness, sid))
                        .is_some_and(|s| s.updated_at > ev.timestamp) {
                        return false;
                    }
                    if ev.mode != AgentMode::Wait {
                        return self.park_batch(&key, ev, harness);
                    }
                    self.unbound_sessions.remove(&format!("{}:{}", harness, sid));
                }
            }
        }
        if persist_log {
            let _ = self.append_event_log(&ev);
        }

        // Handle subagent update nested inside parent session (ignore orphans so subagents never pollute top level)
        if let Some(parent_id) = &ev.parent_session_id {
            let parent_key = format!("{}:{}", project_id, parent_id);
            if let Some(parent) = self.sessions.get_mut(&parent_key) {
                apply_subagent_update(parent, &ev, &harness);
                return true;
            }
            return false;
        }

        // Hook precedence over file watcher: never let a delayed watcher event downgrade a live hook Wait
        // or clobber a session that just received a hook event within the last 10 seconds!
        let is_watcher = ev.source.as_deref() == Some("watcher");
        let is_hook = ev.source.as_deref() == Some("hook");
        if is_watcher {
            if let Some(existing) = self.sessions.get(&key) {
                if existing.mode == AgentMode::Wait
                    && existing.source == "hook"
                    && ev.mode != AgentMode::Wait
                    && ev.mode != AgentMode::Sleep
                {
                    return false;
                }
                if let Some(lh) = existing.last_hook_at {
                    if (ev.timestamp - lh).num_seconds() < 10 {
                        return false;
                    }
                }
            }
        }

        // Check persisted retired ("gone") state so historical replay never resurrects retired sessions!
        let is_persisted_gone = self
            .gone_sessions
            .get(&key)
            .map(|gone_at| ev.timestamp <= *gone_at)
            .unwrap_or(false);
        if !is_persisted_gone && self.gone_sessions.remove(&key).is_some() {
            let _ = self.save_session_state();
        }

        let default_short = default_status_short(ev.mode);
        let short = ev
            .short
            .as_deref()
            .map(|s| clean_display_text(s, 14))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                ev.label
                    .as_deref()
                    .map(|l| clean_display_text(l, 12))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| default_short.to_string())
            });
        let label = ev
            .label
            .as_deref()
            .map(|s| clean_display_text(s, 48))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short.clone());

        let was_waiting = self.sessions.get(&key).is_some_and(has_wait);
        let pending_title = self.pending_titles.get(&sid).cloned();

        let session = self.sessions.entry(key.clone()).or_insert_with(|| {
            let (init_title, init_prio) = if let Some(bt) = bound_title.clone() {
                (Some(bt), TITLE_PRIORITY_BIND)
            } else if let Some((pt, pp)) = pending_title.clone() {
                (Some(pt), pp)
            } else {
                (None, 0)
            };
            AgentSession {
                id: sid.clone(),
                project_id: project_id.clone(),
                harness: harness.clone(),
                mode: ev.mode,
                short: short.clone(),
                label: label.clone(),
                title: init_title,
                title_priority: init_prio,
                last_message: None,
                cwd: ev.cwd.clone(),
                traj: Vec::new(),
                subs: Vec::new(),
                terminal: TerminalTarget::default(),
                started_at: ev.timestamp,
                updated_at: ev.timestamp,
                leaving: false,
                gone: is_persisted_gone,
                source: ev.source.clone().unwrap_or_else(|| "event".to_string()),
                last_hook_at: if is_hook { Some(ev.timestamp) } else { None },
                remote_host: ev.remote_host.clone(),
            }
        });

        session.harness = harness;
        session.mode = ev.mode;
        session.short = short;
        session.label = label.clone();
        if let Some(t) = bound_title {
            session.title = Some(t);
            session.title_priority = TITLE_PRIORITY_BIND;
        } else if let Some(th) = ev.title_hint.as_deref().map(|s| clean_display_text(s, 48)).filter(|s| !s.is_empty()) {
            if ev.title_priority >= session.title_priority && (ev.title_priority > TITLE_PRIORITY_FIRST_PROMPT || session.title.is_none()) {
                session.title = Some(th);
                session.title_priority = ev.title_priority;
            }
        } else if let Some((pt, pp)) = pending_title {
            if pp > session.title_priority {
                session.title = Some(pt);
                session.title_priority = pp;
            }
        }
        if let Some(lm) = ev.last_message.as_deref().map(|s| clean_display_text(s, 160)).filter(|s| !s.is_empty()) {
            session.last_message = Some(lm);
        }
        if ev.cwd.is_some() {
            session.cwd = ev.cwd.clone();
        }
        session.updated_at = ev.timestamp;
        session.gone = is_persisted_gone;
        session.leaving = false;
        if is_hook {
            session.last_hook_at = Some(ev.timestamp);
        }
        if let Some(src) = ev.source {
            session.source = src;
        }
        if ev.remote_host.is_some() {
            session.remote_host = ev.remote_host;
        }

        if let Some(term) = ev.terminal {
            merge_terminal(&mut session.terminal, term);
        } else if let Some(cwd) = &ev.cwd {
            if session.terminal.cwd.is_none() {
                session.terminal.cwd = Some(cwd.clone());
            }
        }

        let traj_msg = ev.traj_text.filter(|s| !s.trim().is_empty()).unwrap_or(label);
        let should_push_traj = session
            .traj
            .first()
            .map(|first| first.text != traj_msg)
            .unwrap_or(true);
        if should_push_traj {
            session.traj.insert(
                0,
                TrajEntry {
                    at: ev.timestamp,
                    text: traj_msg,
                },
            );
            session.traj.truncate(MAX_TRAJ_ENTRIES);
        }

        // Only transition into Wait triggers the "call you" alert banner
        if has_wait(session) && !was_waiting {
            self.alert = Some(AlertBanner {
                project_id: project_id.clone(),
                session_id: sid,
                triggered_at: ev.timestamp,
            });
        } else if !has_wait(session) {
            // If the waiting agent resumed or finished, clear its alert
            if let Some(a) = &self.alert {
                if a.project_id == project_id && a.session_id == sid {
                    self.alert = None;
                }
            }
        }

        true
    }

    fn ingest_unbound_event(&mut self, ev: AttentionEvent, harness: String) {
        if let Some(parent_id) = &ev.parent_session_id {
            let parent_key = format!("{}:{}", harness, parent_id);
            if let Some(parent) = self.unbound_sessions.get_mut(&parent_key) {
                apply_subagent_update(parent, &ev, &harness);
            }
            return;
        }

        let sid = if ev.session_id.is_empty() {
            format!("{}-default", harness)
        } else {
            ev.session_id.clone()
        };
        let key = format!("{}:{}", harness, sid);
        if ev.metadata_only {
            if let Some(sess) = self.unbound_sessions.get_mut(&key) {
                if let Some(th) = ev.title_hint.as_deref().map(|s| clean_display_text(s, 48)).filter(|s| !s.is_empty()) {
                    if ev.title_priority >= sess.title_priority {
                        sess.title = Some(th);
                        sess.title_priority = ev.title_priority;
                    }
                }
                if let Some(lm) = ev.last_message.as_deref().map(|s| clean_display_text(s, 160)).filter(|s| !s.is_empty()) {
                    sess.last_message = Some(lm);
                }
            }
            return;
        }
        let is_watcher = ev.source.as_deref() == Some("watcher");
        let is_hook = ev.source.as_deref() == Some("hook");

        if is_watcher {
            if let Some(existing) = self.unbound_sessions.get(&key) {
                if existing.mode == AgentMode::Wait && ev.mode != AgentMode::Wait && ev.mode != AgentMode::Sleep {
                    return;
                }
                if let Some(lh) = existing.last_hook_at {
                    if (ev.timestamp - lh).num_seconds() < 10 {
                        return;
                    }
                }
            }
        }

        let default_short = default_status_short(ev.mode);
        let short = ev
            .short
            .as_deref()
            .map(|s| clean_display_text(s, 14))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                ev.label
                    .as_deref()
                    .map(|l| clean_display_text(l, 12))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| default_short.to_string())
            });
        let label = ev
            .label
            .as_deref()
            .map(|s| clean_display_text(s, 48))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short.clone());
        let pending_title = self.pending_titles.get(&sid).cloned();

        let session = self
            .unbound_sessions
            .entry(key)
            .or_insert_with(|| AgentSession {
                id: sid,
                project_id: String::new(),
                harness: harness.clone(),
                mode: ev.mode,
                short: short.clone(),
                label: label.clone(),
                title: pending_title.as_ref().map(|(t, _)| t.clone()),
                title_priority: pending_title.as_ref().map(|(_, p)| *p).unwrap_or(0),
                last_message: None,
                cwd: ev.cwd.clone(),
                traj: Vec::new(),
                subs: Vec::new(),
                terminal: TerminalTarget::default(),
                started_at: ev.timestamp,
                updated_at: ev.timestamp,
                leaving: false,
                gone: false,
                source: ev.source.clone().unwrap_or_else(|| "event".to_string()),
                last_hook_at: if is_hook { Some(ev.timestamp) } else { None },
                remote_host: ev.remote_host.clone(),
            });

        session.harness = harness;
        session.mode = ev.mode;
        session.short = short;
        session.label = label.clone();
        if let Some(th) = ev.title_hint.as_deref().map(|s| clean_display_text(s, 48)).filter(|s| !s.is_empty()) {
            if ev.title_priority >= session.title_priority && (ev.title_priority > TITLE_PRIORITY_FIRST_PROMPT || session.title.is_none()) {
                session.title = Some(th);
                session.title_priority = ev.title_priority;
            }
        }
        if let Some(lm) = ev.last_message.as_deref().map(|s| clean_display_text(s, 160)).filter(|s| !s.is_empty()) {
            session.last_message = Some(lm);
        }
        if ev.cwd.is_some() {
            session.cwd = ev.cwd.clone();
        }
        session.updated_at = ev.timestamp;
        session.gone = false;
        session.leaving = false;
        if is_hook {
            session.last_hook_at = Some(ev.timestamp);
        }
        if let Some(src) = ev.source {
            session.source = src;
        }
        if ev.remote_host.is_some() {
            session.remote_host = ev.remote_host;
        }
        if let Some(term) = ev.terminal {
            merge_terminal(&mut session.terminal, term);
        } else if let Some(cwd) = &ev.cwd {
            if session.terminal.cwd.is_none() {
                session.terminal.cwd = Some(cwd.clone());
            }
        }
        let traj_msg = ev.traj_text.filter(|s| !s.trim().is_empty()).unwrap_or(label);
        let should_push_traj = session
            .traj
            .first()
            .map(|first| first.text != traj_msg)
            .unwrap_or(true);
        if should_push_traj {
            session.traj.insert(
                0,
                TrajEntry {
                    at: ev.timestamp,
                    text: traj_msg,
                },
            );
            session.traj.truncate(MAX_TRAJ_ENTRIES);
        }

        self.prune_unbound_pool(Utc::now().max(ev.timestamp));
    }

    pub fn clear_alert(&mut self) {
        self.alert = None;
    }

    pub fn set_join_banner(&mut self, banner: Option<JoinBanner>) {
        if let Some(b) = &banner {
            if b.phase == JoinPhase::Joined {
                self.fresh_project_id = Some(b.project_id.clone());
            }
        }
        self.join = banner;
    }

    pub fn join_banner(&self) -> Option<&JoinBanner> {
        self.join.as_ref()
    }

    pub fn clear_fresh(&mut self) {
        self.fresh_project_id = None;
    }

    /// Called when the user leaves a project's detail view: completed (`Sleep`) agents wave goodbye.
    pub fn mark_project_seen(&mut self, project_id: &str) -> Vec<String> {
        let mut retiring = Vec::new();
        for (key, s) in &mut self.sessions {
            if s.project_id == project_id && s.mode == AgentMode::Sleep && !has_wait(s) && !s.gone && !s.leaving {
                s.leaving = true;
                retiring.push(key.clone());
            }
        }
        retiring
    }

    /// Finalize goodbye animation so retired sessions disappear cleanly AND persist `gone` across restarts.
    pub fn finish_leaving(&mut self, keys: &[String]) {
        let now = Utc::now();
        let mut any = false;
        for k in keys {
            if let Some(s) = self.sessions.get_mut(k) {
                if s.leaving {
                    s.leaving = false;
                    s.gone = true;
                    self.gone_sessions.insert(k.clone(), now);
                    any = true;
                }
            }
        }
        if any {
            let _ = self.save_session_state();
        }
    }

    /// Event-driven handler invoked when OS process-exit watcher detects an agent PID exited.
    /// Per spec §2: if the session is not already in `Sleep` or `gone`, transition it to `Disconnected`.
    pub fn handle_pid_exit(&mut self, pid: u32, now: DateTime<Utc>) -> bool {
        let mut changed = false;
        for s in self.sessions.values_mut() {
            if s.gone || s.remote_host.is_some() {
                continue;
            }
            if s.terminal.pid == Some(pid) && s.mode != AgentMode::Sleep && s.mode != AgentMode::Disconnected {
                s.mode = AgentMode::Disconnected;
                s.short = "没连上".to_string();
                s.label = "原进程已退出".to_string();
                s.updated_at = now;
                if let Some(a) = &self.alert {
                    if a.project_id == s.project_id && a.session_id == s.id {
                        self.alert = None;
                    }
                }
                changed = true;
            }
        }
        for s in self.unbound_sessions.values_mut() {
            if s.gone || s.remote_host.is_some() {
                continue;
            }
            if s.terminal.pid == Some(pid) && s.mode != AgentMode::Sleep && s.mode != AgentMode::Disconnected {
                s.mode = AgentMode::Disconnected;
                s.short = "没连上".to_string();
                s.label = "原进程已退出".to_string();
                s.updated_at = now;
            }
        }
        changed
    }

    /// Reconstruct recent session state directly from each harness's native session files on startup/crash recovery.
    pub fn recover_from_harness_files(&mut self, user_home: &Path) -> usize {
        let events = collect_recovery_events(user_home);
        let mut applied = self.apply_recovered_events(events, Utc::now());
        let bound: Vec<AttentionEvent> = self
            .missing_bound_sessions()
            .iter()
            .flat_map(|(h, sid)| hydrate_session_from_native_files(user_home, h, sid))
            .collect();
        if !bound.is_empty() {
            applied += self.apply_recovered_events(bound, Utc::now());
        }
        applied
    }

    /// Apply a batch of pre-parsed native recovery events (computed lock-free on a background thread),
    /// retaining only "current" state: active/waiting sessions within 24h, and completed (`Sleep`)
    /// sessions only when their last event is within the last 2 hours.
    pub fn apply_recovered_events(
        &mut self,
        events: Vec<AttentionEvent>,
        now: DateTime<Utc>,
    ) -> usize {
        let pre_existing: HashSet<String> = self.sessions.keys().cloned().collect();
        let mut applied = 0usize;
        let live_alert = self.alert.clone();
        for ev in events {
            if self.apply_event_inner(ev, false) {
                applied += 1;
            }
        }

        // Prune recovered sessions that finished more than 2 hours ago (yesterday's done tasks stay hidden!)
        let sub_stale_cutoff = now - Duration::minutes(15);
        self.sessions.retain(|k, s| {
            if pre_existing.contains(k) {
                return true;
            }
            if !is_current_session(s, now) {
                return false;
            }
            // Drop stale/abandoned subagents whose last event is far older than the parent's latest event
            // or older than 15 minutes at recovery time.
            s.subs.retain(|sub| {
                sub.mode == AgentMode::Wait || (sub.updated_at + Duration::minutes(5) >= s.updated_at
                    && sub.updated_at >= sub_stale_cutoff)
            });
            true
        });

        // Never replace a live wait with stale recovery alerts.
        self.alert = live_alert.filter(|a| self.sessions
            .get(&format!("{}:{}", a.project_id, a.session_id)).is_some_and(has_wait));
        applied
    }

    /// Reconcile staleness & local process liveness so dead/stuck agents never falsely show "working".
    pub fn reconcile_staleness<F>(&mut self, now: DateTime<Utc>, is_pid_alive: F) -> bool
    where
        F: Fn(u32) -> bool,
    {
        let mut changed = false;
        for s in self.sessions.values_mut() {
            if s.gone {
                continue;
            }
            // Check local PID liveness when PID is known and not remote (including Wait so killed terminals don't stick forever!)
            if s.remote_host.is_none() {
                if let Some(pid) = s.terminal.pid {
                    if (s.mode.is_active() || s.mode == AgentMode::Wait) && !is_pid_alive(pid) {
                        s.mode = AgentMode::Disconnected;
                        s.short = "没连上".to_string();
                        s.label = "原进程已退出".to_string();
                        s.updated_at = now;
                        changed = true;
                        continue;
                    }
                }
            }
            // If active with no updates for > STALE_ACTIVE_SECONDS, mark Uncertain
            if s.mode.is_active() && (now - s.updated_at).num_seconds() > STALE_ACTIVE_SECONDS {
                s.mode = AgentMode::Uncertain;
                s.short = "不确定".to_string();
                s.label = "长时间没有新事件，状态不确定".to_string();
                changed = true;
            }
        }
        changed
    }

    pub fn add_todo(&mut self, text: &str, project_id: Option<String>) -> Result<Option<TodoItem>> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let pid = project_id.filter(|id| self.projects.iter().any(|p| &p.id == id));
        let item = TodoItem {
            id: Uuid::new_v4().to_string(),
            text: trimmed.to_string(),
            done: false,
            done_at: None,
            project_id: pid,
            created_at: Utc::now(),
        };
        self.todos.push(item.clone());
        self.save_todos()?;
        Ok(Some(item))
    }

    pub fn toggle_todo(&mut self, id: &str) -> Result<bool> {
        if let Some(t) = self.todos.iter_mut().find(|t| t.id == id) {
            t.done = !t.done;
            t.done_at = if t.done { Some(Utc::now()) } else { None };
            self.save_todos()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn move_todo(&mut self, id: &str, project_id: Option<String>) -> Result<bool> {
        let pid = project_id.filter(|p| self.projects.iter().any(|proj| &proj.id == p));
        if let Some(t) = self.todos.iter_mut().find(|t| t.id == id) {
            t.project_id = pid;
            self.save_todos()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn delete_todo(&mut self, id: &str) -> Result<bool> {
        let before = self.todos.len();
        self.todos.retain(|t| t.id != id);
        if self.todos.len() != before {
            self.save_todos()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Completed todos from previous calendar days are automatically cleared the next day.
    pub fn prune_old_done_todos(&mut self, now: DateTime<Utc>) -> bool {
        if self.todos.is_empty() { return false; }
        let today = now.with_timezone(&Local).date_naive();
        let before = self.todos.len();
        self.todos.retain(|t| {
            if !t.done {
                return true;
            }
            match t.done_at {
                Some(done_at) => done_at.with_timezone(&Local).date_naive() >= today,
                None => false,
            }
        });
        if self.todos.len() != before {
            let _ = self.save_todos();
            return true;
        }
        false
    }

    pub fn update_prefs(&mut self, prefs: Prefs) -> Result<()> {
        self.prefs = prefs;
        self.save_prefs()
    }

    pub fn toggle_theme(&mut self) -> Result<ThemeMode> {
        self.prefs.theme = match self.prefs.theme {
            ThemeMode::Night => ThemeMode::Day,
            ThemeMode::Day => ThemeMode::Night,
        };
        self.save_prefs()?;
        Ok(self.prefs.theme)
    }

    pub fn toggle_egg(&mut self) -> Result<bool> {
        self.prefs.egg = !self.prefs.egg;
        self.save_prefs()?;
        Ok(self.prefs.egg)
    }

    /// Pick the best target session for "前往" on a project (waiting > active > most recent).
    pub fn best_session_for_project(&self, project_id: &str) -> Option<&AgentSession> {
        let mut list: Vec<&AgentSession> = self
            .sessions
            .values()
            .filter(|s| s.project_id == project_id && !s.gone && !expired(s, Utc::now()))
            .collect();
        list.sort_by(|a, b| {
            let pa = session_priority(visible_mode(a));
            let pb = session_priority(visible_mode(b));
            pa.cmp(&pb).then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        list.into_iter().next()
    }

    /// Find a specific session inside a project (falling back to `best_session_for_project`).
    pub fn find_session_for_project(
        &self,
        project_id: &str,
        session_id: Option<&str>,
    ) -> Option<&AgentSession> {
        if let Some(sid) = session_id.filter(|s| !s.trim().is_empty()) {
            let key = format!("{}:{}", project_id, sid);
            if let Some(s) = self.sessions.get(&key).filter(|s| !s.gone && !expired(s, Utc::now())) {
                return Some(s);
            }
        }
        self.best_session_for_project(project_id)
    }

    pub(crate) fn expiry_changes(&self) -> tokio::sync::watch::Receiver<Option<DateTime<Utc>>> {
        self.expiry.subscribe()
    }

    fn schedule_expiry(&self) {
        let next = self.sessions.values()
            .filter(|s| !s.gone && s.mode == AgentMode::Sleep && !has_wait(s))
            .map(|s| s.updated_at + Duration::hours(DONE_MAX_AGE_HOURS))
            .min();
        self.expiry.send_if_modified(|current| {
            if *current == next { return false; }
            *current = next;
            true
        });
    }

    pub fn snapshot(&mut self, now: DateTime<Utc>, daemon_ok: bool) -> IslandSnapshot {
        self.sessions.retain(|_, s| !expired(s, now));
        self.schedule_expiry();
        self.prune_old_done_todos(now);

        // Group references once. Materialize only the public view, never a second
        // copy of the session, its working directory or its private metadata.
        let mut grouped: HashMap<&str, Vec<&AgentSession>> = HashMap::new();
        for session in self.sessions.values().filter(|s| !s.gone) {
            grouped.entry(&session.project_id).or_default().push(session);
        }
        let mut drift = HashMap::new();
        let mut color_for = |name: &str| {
            Self::color_for(&mut self.harness_colors, &mut self.next_fallback_color, name)
        };
        let mut project_views = Vec::with_capacity(self.projects.len());
        for p in &self.projects {
            let mut sess = grouped.remove(p.id.as_str()).unwrap_or_default();
            sess.sort_by(|a, b| {
                session_priority(visible_mode(a))
                    .cmp(&session_priority(visible_mode(b)))
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
            });

            let score = project_score(&sess);
            let earliest = sess.iter().map(|s| s.started_at).min().unwrap_or(p.registered_at);
            let elapsed = format_elapsed(now, earliest);
            let note = match score {
                0 => "等你".to_string(),
                2 => "可以收了".to_string(),
                3 => "空闲".to_string(),
                _ => elapsed.clone(),
            };

            let mut agent_views = Vec::with_capacity(sess.len());
            for s in sess {
                let color = color_for(&s.harness);
                // On-demand Uncertain evaluation (zero polling timers!)
                let (eff_mode, eff_short, eff_label) = if let Some(child) = s.subs.iter()
                    .find(|child| s.mode != AgentMode::Wait && child.mode == AgentMode::Wait)
                {
                    (AgentMode::Wait, "子任务等你".into(), child.label.clone())
                } else if s.mode != AgentMode::Wait && *drift.entry(s.harness.as_str()).or_insert_with(|| is_harness_drifted(&s.harness)) {
                    (
                        AgentMode::Uncertain,
                        "不确定".to_string(),
                        "事件格式可能已变化，请运行 island doctor".to_string(),
                    )
                } else if s.mode.is_active()
                    && (now - s.updated_at).num_seconds() > STALE_ACTIVE_SECONDS
                {
                    (
                        AgentMode::Uncertain,
                        "不确定".to_string(),
                        "长时间没有新事件，状态不确定".to_string(),
                    )
                } else {
                    (s.mode, s.short.clone(), s.label.clone())
                };
                let mut subs = Vec::with_capacity(s.subs.len());
                for sub in &s.subs {
                    let sc = color_for(&sub.harness);
                    subs.push(SubAgentView {
                        id: sub.id.clone(),
                        harness: sub.harness.clone(),
                        color: sc,
                        mode: sub.mode,
                        label: sub.label.clone(),
                    });
                }
                let traj = s
                    .traj
                    .iter()
                    .enumerate()
                    .map(|(idx, e)| TrajView {
                        t: if idx == 0 && (now - e.at).num_seconds() < 90 {
                            "现在".to_string()
                        } else {
                            format_short_ago(now, e.at)
                        },
                        text: e.text.clone(),
                    })
                    .collect();
                agent_views.push(AgentView {
                    key: format!("{}:{}", p.id, s.id),
                    id: s.id.clone(),
                    harness: s.harness.clone(),
                    color,
                    mode: eff_mode,
                    short: eff_short,
                    label: eff_label,
                    title: s.title.clone(),
                    last_message: s.last_message.clone(),
                    leaving: s.leaving,
                    traj,
                    subs,
                    terminal: s.terminal.clone(),
                    source: s.source.clone(),
                    remote_host: s.remote_host.clone(),
                });
            }

            let ptodos: Vec<TodoItem> = self
                .todos
                .iter()
                .filter(|t| t.project_id.as_deref() == Some(p.id.as_str()))
                .cloned()
                .collect();

            project_views.push(ProjectView {
                id: p.id.clone(),
                name: p.name.clone(),
                desc: p.desc.clone(),
                color: p.color.clone(),
                path: p.path.clone(),
                display_path: self.display_paths.entry(p.id.clone())
                    .or_insert_with(|| display_path(&p.path)).clone(),
                score,
                note,
                elapsed,
                agents: agent_views,
                todos: ptodos,
            });
        }

        // Sort: Wait (0) -> Active/Uncertain/Disconnected (1) -> Done (2) -> Idle (3)
        project_views.sort_by(|a, b| a.score.cmp(&b.score).then_with(|| a.name.cmp(&b.name)));

        let loose_todos: Vec<TodoItem> = self
            .todos
            .iter()
            .filter(|t| t.project_id.is_none())
            .cloned()
            .collect();

        IslandSnapshot {
            daemon_ok,
            daemon_port: self.daemon_port,
            generated_at: now,
            prefs: self.prefs.clone(),
            projects: project_views,
            loose_todos,
            alert: self.alert.clone(),
            join: self.join.clone(),
            fresh_project_id: self.fresh_project_id.clone(),
            harness_colors: self.harness_colors.clone(),
        }
    }

    fn save_registry(&self) -> Result<()> {
        write_json_atomic(
            &self.home.join("registry.json"),
            &RegistryFile {
                projects: self.projects.clone(),
            },
        )
    }

    fn save_todos(&self) -> Result<()> {
        write_json_atomic(
            &self.home.join("todos.json"),
            &TodosFile {
                todos: self.todos.clone(),
            },
        )
    }

    fn save_prefs(&self) -> Result<()> {
        write_json_atomic(&self.home.join("prefs.json"), &self.prefs)
    }

    fn save_bindings(&self) -> Result<()> {
        write_json_atomic(
            &self.home.join("bindings.json"),
            &BindingsFile {
                bindings: self.bindings.clone(),
            },
        )
    }

    fn save_session_state(&self) -> Result<()> {
        write_json_atomic(
            &self.home.join("session_state.json"),
            &SessionStateFile {
                gone: self.gone_sessions.clone(),
                exec_parents: self.exec_parents.clone(),
            },
        )
    }

    fn append_event_log(&mut self, ev: &AttentionEvent) -> Result<()> {
        if self.event_log.is_none() {
            let log_path = self.home.join("events.jsonl");
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)?;
            self.event_log = Some(f);
        }
        let line = serde_json::to_string(ev)?;
        if let Some(f) = self.event_log.as_mut() {
            if writeln!(f, "{}", line).is_err() {
                self.event_log = None;
            }
        }
        Ok(())
    }
}

/// Read the first `max_lines` non-empty lines of a file (fast O(1) header scan for title/meta).
fn read_head_lines(path: &Path, max_lines: usize) -> Vec<String> {
    use std::io::{BufRead, BufReader};
    let Ok(f) = fs::File::open(path) else {
        return Vec::new();
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .take(max_lines)
        .collect()
}

/// Lock-free background scan of recent (<=24h) native harness session files.
/// Only reads file heads (for meta/title) + last 32KB tails (for current state), pruning old
/// Codex date directories (`YYYY/MM/DD`) and avoiding subprocess calls so cold startup stays fast.
pub fn collect_recovery_events(user_home: &Path) -> Vec<AttentionEvent> {
    use std::time::{Duration as StdDur, SystemTime};
    let cutoff = SystemTime::now()
        .checked_sub(StdDur::from_secs(24 * 3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut out = Vec::new();

    // 1. Claude transcripts (~/.claude/projects/**/*.jsonl)
    let claude_root = user_home.join(".claude").join("projects");
    if claude_root.exists() {
        let mut files = Vec::new();
        collect_recent_files(&claude_root, cutoff, ".jsonl", &mut files);
        // Main files first so subagents can attach cleanly
        files.sort_by_key(|p| {
            p.to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase()
                .contains("/subagents/")
        });
        for fp in files.into_iter().take(60) {
            let norm = fp.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            let is_sub = norm.contains("/subagents/");
            let stem = fp.file_stem().map(|s| s.to_string_lossy().to_string());
            let file_len = fs::metadata(&fp).map(|m| m.len()).unwrap_or(0);
            if !is_sub && file_len > 32 * 1024 {
                // Capture first-prompt/title metadata from file head without reading the whole file
                for line in read_head_lines(&fp, 12) {
                    if let Some(mut ev) = crate::adapters::claude::parse_transcript_line_with_context(
                        &line,
                        None,
                        false,
                        None,
                    ) {
                        if ev.title_hint.is_some() {
                            ev.metadata_only = true;
                            out.push(ev);
                            break;
                        }
                    }
                }
            }
            for line in crate::replay::read_tail_lines(&fp, 32 * 1024) {
                if let Some(ev) = crate::adapters::claude::parse_transcript_line_with_context(
                    &line,
                    None,
                    is_sub,
                    stem.as_deref(),
                ) {
                    out.push(ev);
                }
            }
        }
    }

    // 2. Codex rollouts (~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl)
    let codex_dir = user_home.join(".codex");
    let codex_sessions = codex_dir.join("sessions");
    if codex_sessions.exists() {
        let index_titles = crate::adapters::codex::load_session_index_titles(&codex_dir);
        let mut files = Vec::new();
        // A resumed thread is appended to its original creation-day directory.
        // Filter on the file mtime, not the directory date. Read recent headers
        // before capping tails so bulk exec jobs cannot crowd out conversations.
        collect_recent_files(&codex_sessions, cutoff, ".jsonl", &mut files);
        files.sort_by_cached_key(|p| std::cmp::Reverse(p.metadata().and_then(|m| m.modified()).ok()));
        let mut main_files = Vec::new();
        let mut sub_files = Vec::new();
        let mut exec_files = Vec::new();
        for fp in files {
            if let Some(meta) = read_first_codex_meta(&fp) {
                if meta.is_guardian {
                    continue;
                }
                if meta.is_exec {
                    exec_files.push((fp, meta));
                } else if meta.parent_thread_id.is_some() {
                    sub_files.push((fp, meta));
                } else {
                    main_files.push((fp, meta));
                }
            }
        }
        for (fp, meta) in main_files.into_iter().chain(sub_files).chain(exec_files).take(80) {
            if meta.parent_thread_id.is_none() {
                if let Some(t) = index_titles.get(&meta.session_id) {
                    out.push(crate::adapters::codex::make_session_title_event(
                        &meta,
                        t.clone(),
                    ));
                } else if fs::metadata(&fp).map(|m| m.len()).unwrap_or(0) > 32 * 1024 {
                    for line in read_head_lines(&fp, 16) {
                        if let Some(mut ev) =
                            crate::adapters::codex::parse_rollout_line(&line, &meta)
                        {
                            if ev.title_hint.is_some() {
                                ev.metadata_only = true;
                                out.push(ev);
                                break;
                            }
                        }
                    }
                }
            }
            for line in crate::replay::read_tail_lines(&fp, 32 * 1024) {
                if let Some(ev) = crate::adapters::codex::parse_rollout_line(&line, &meta) {
                    out.push(ev);
                }
            }
        }
    }

    // 3. Antigravity transcripts (~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl)
    let agy_root = user_home.join(".gemini").join("antigravity").join("brain");
    if agy_root.exists() {
        let mut files = Vec::new();
        collect_recent_agy_transcripts(&agy_root, cutoff, &mut files);
        // read_dir order is by name, not time: keep the 30 most recently written conversations.
        files.sort_by_key(|p| {
            std::cmp::Reverse(
                fs::metadata(p)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH),
            )
        });
        for fp in files.into_iter().take(30) {
            let conv_id = fp
                .ancestors()
                .nth(3)
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "antigravity".to_string());
            // Fast Connect-HTTP-only metadata lookup (never spawns subprocess during cold boot!)
            let meta =
                crate::adapters::antigravity::fetch_conversation_meta_fast(user_home, &conv_id)
                    .unwrap_or_default();
            for line in crate::replay::read_tail_lines(&fp, 32 * 1024) {
                if let Some(ev) = crate::adapters::antigravity::parse_transcript_line_with_meta(
                    &conv_id, &line, &meta,
                ) {
                    out.push(ev);
                }
            }
        }
    }

    // 4. DeepSeek Harness (~/.dsh/sessions/**/session.v4.jsonl.zstd)
    let dsh_root = user_home.join(".dsh").join("sessions");
    if dsh_root.exists() {
        let mut files = Vec::new();
        collect_recent_files(&dsh_root, cutoff, ".zstd", &mut files);
        for fp in files.into_iter().take(20) {
            if let Ok(lines) = crate::adapters::deepseek::read_dsh_lines(&fp) {
                let mut meta = crate::adapters::deepseek::DshSessionMeta::default();
                for l in &lines {
                    if let Some(ev) = crate::adapters::deepseek::parse_dsh_v4_line(l, &mut meta) {
                        out.push(ev);
                    }
                }
            }
        }
    }

    out
}

/// Locate and read a specific session's native harness file(s) so `island bind` can immediately
/// display an already-finished or unpooled session (title, last_message, mode) for all 4 harnesses:
/// Claude, Codex, Antigravity, and DeepSeek Harness.
pub fn hydrate_session_from_native_files(
    user_home: &Path,
    harness: &str,
    session_id: &str,
) -> Vec<AttentionEvent> {
    let norm_h = normalize_harness(harness);
    let mut out = Vec::new();
    match norm_h.as_str() {
        "antigravity" => {
            let brain = user_home.join(".gemini").join("antigravity").join("brain");
            let mut transcript = brain
                .join(session_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let mut resolved_id = session_id.to_string();
            if !transcript.is_file() && brain.is_dir() {
                if let Ok(entries) = fs::read_dir(&brain) {
                    for e in entries.flatten() {
                        let name = e.file_name().to_string_lossy().to_string();
                        if name.starts_with(session_id) {
                            let cand = e
                                .path()
                                .join(".system_generated")
                                .join("logs")
                                .join("transcript.jsonl");
                            if cand.is_file() {
                                transcript = cand;
                                resolved_id = name;
                                break;
                            }
                        }
                    }
                }
            }
            if transcript.is_file() {
                let meta = crate::adapters::antigravity::fetch_conversation_meta_fast(
                    user_home,
                    &resolved_id,
                )
                .unwrap_or_default();
                let file_len = fs::metadata(&transcript).map(|m| m.len()).unwrap_or(0);
                if file_len > 64 * 1024 {
                    for line in read_head_lines(&transcript, 16) {
                        if let Some(mut ev) =
                            crate::adapters::antigravity::parse_transcript_line_with_meta(
                                session_id, &line, &meta,
                            )
                        {
                            if ev.title_hint.is_some() {
                                ev.metadata_only = true;
                                out.push(ev);
                                break;
                            }
                        }
                    }
                }
                for line in crate::replay::read_tail_lines(&transcript, 64 * 1024) {
                    if let Some(ev) = crate::adapters::antigravity::parse_transcript_line_with_meta(
                        session_id, &line, &meta,
                    ) {
                        out.push(ev);
                    }
                }
            }
        }
        "claude" => {
            let projects_dir = user_home.join(".claude").join("projects");
            if let Some(fp) = find_claude_session_file(&projects_dir, session_id) {
                let file_len = fs::metadata(&fp).map(|m| m.len()).unwrap_or(0);
                if file_len > 64 * 1024 {
                    for line in read_head_lines(&fp, 16) {
                        if let Some(mut ev) =
                            crate::adapters::claude::parse_transcript_line_with_context(
                                &line, None, false, None,
                            )
                        {
                            if ev.title_hint.is_some() {
                                ev.metadata_only = true;
                                out.push(ev);
                                break;
                            }
                        }
                    }
                }
                for line in crate::replay::read_tail_lines(&fp, 64 * 1024) {
                    if let Some(ev) = crate::adapters::claude::parse_transcript_line_with_context(
                        &line, None, false, None,
                    ) {
                        out.push(ev);
                    }
                }
            }
        }
        "codex" => {
            let codex_dir = user_home.join(".codex");
            let sessions_dir = codex_dir.join("sessions");
            if let Some(fp) = find_codex_session_file(&sessions_dir, session_id) {
                if let Some(meta) = read_first_codex_meta(&fp) {
                    let index_titles = crate::adapters::codex::load_session_index_titles(&codex_dir);
                    if let Some(t) = index_titles.get(&meta.session_id) {
                        out.push(crate::adapters::codex::make_session_title_event(
                            &meta,
                            t.clone(),
                        ));
                    } else if fs::metadata(&fp).map(|m| m.len()).unwrap_or(0) > 64 * 1024 {
                        for line in read_head_lines(&fp, 20) {
                            if let Some(mut ev) =
                                crate::adapters::codex::parse_rollout_line(&line, &meta)
                            {
                                if ev.title_hint.is_some() {
                                    ev.metadata_only = true;
                                    out.push(ev);
                                    break;
                                }
                            }
                        }
                    }
                    for line in crate::replay::read_tail_lines(&fp, 64 * 1024) {
                        if let Some(ev) = crate::adapters::codex::parse_rollout_line(&line, &meta) {
                            out.push(ev);
                        }
                    }
                }
            }
        }
        "deepseek" => {
            let dsh_dir = user_home.join(".dsh").join("sessions");
            if let Some(fp) = find_dsh_session_file(&dsh_dir, session_id) {
                if let Ok(lines) = crate::adapters::deepseek::read_dsh_lines(&fp) {
                    let mut meta = crate::adapters::deepseek::DshSessionMeta::default();
                    for l in &lines {
                        if let Some(ev) = crate::adapters::deepseek::parse_dsh_v4_line(l, &mut meta)
                        {
                            out.push(ev);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn find_claude_session_file(projects_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(projects_dir).ok()?;
    let exact_name = format!("{}.jsonl", session_id);
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let cand = p.join(&exact_name);
            if cand.is_file() {
                return Some(cand);
            }
        } else if p
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| n.eq_ignore_ascii_case(&exact_name))
            .unwrap_or(false)
        {
            return Some(p);
        }
    }
    None
}

fn find_codex_session_file(dir: &Path, session_id: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let needle = session_id.to_ascii_lowercase();
    let mut dirs_to_visit = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            dirs_to_visit.push(p);
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".jsonl") && lower.contains(&needle) {
                return Some(p);
            }
        }
    }
    dirs_to_visit.sort();
    dirs_to_visit.reverse();
    for sub in dirs_to_visit {
        if let Some(found) = find_codex_session_file(&sub, session_id) {
            return Some(found);
        }
    }
    None
}

fn find_dsh_session_file(dsh_sessions: &Path, session_id: &str) -> Option<PathBuf> {
    if !dsh_sessions.is_dir() {
        return None;
    }
    let direct_dir = dsh_sessions.join(session_id);
    if direct_dir.is_dir() {
        for cand in ["session.v4.jsonl.zstd", "session.v4.jsonl"] {
            let fp = direct_dir.join(cand);
            if fp.is_file() {
                return Some(fp);
            }
        }
    }
    let mut all = Vec::new();
    collect_recent_files(dsh_sessions, std::time::SystemTime::UNIX_EPOCH, ".zstd", &mut all);
    collect_recent_files(dsh_sessions, std::time::SystemTime::UNIX_EPOCH, ".jsonl", &mut all);
    for fp in &all {
        if fp
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(&session_id.to_ascii_lowercase())
        {
            return Some(fp.clone());
        }
    }
    for fp in all {
        if let Ok(lines) = crate::adapters::deepseek::read_dsh_lines(&fp) {
            if let Some(first) = lines.first() {
                if first.contains(session_id) {
                    return Some(fp);
                }
            }
        }
    }
    None
}

/// Fast targeted lookup of `~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl`
/// without recursively traversing artifacts/images/scratch subtrees!
fn collect_recent_agy_transcripts(
    agy_root: &Path,
    cutoff: std::time::SystemTime,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(agy_root) else {
        return;
    };
    for entry in entries.flatten() {
        let conv_dir = entry.path();
        if !conv_dir.is_dir() {
            continue;
        }
        let candidate = conv_dir
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() {
                if let Ok(mtime) = meta.modified() {
                    if mtime >= cutoff {
                        out.push(candidate);
                    }
                }
            }
        }
    }
}

fn has_wait(s: &AgentSession) -> bool {
    s.mode == AgentMode::Wait || s.subs.iter().any(|child| child.mode == AgentMode::Wait)
}

fn visible_mode(s: &AgentSession) -> AgentMode {
    if has_wait(s) { AgentMode::Wait } else { s.mode }
}

fn project_score(sess: &[&AgentSession]) -> u8 {
    if sess.is_empty() {
        return 3;
    }
    if sess.iter().any(|s| has_wait(s)) {
        return 0;
    }
    if sess.iter().any(|s| s.mode != AgentMode::Sleep) {
        return 1;
    }
    2
}

fn session_priority(mode: AgentMode) -> u8 {
    match mode {
        AgentMode::Wait => 0,
        AgentMode::Disconnected => 1,
        AgentMode::Uncertain => 2,
        AgentMode::Hop => 3,
        AgentMode::Think => 4,
        AgentMode::Sleep => 5,
    }
}

fn default_status_short(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Hop => "干活中",
        AgentMode::Think => "思考中",
        AgentMode::Wait => "等你确认",
        AgentMode::Sleep => "做完了",
        AgentMode::Uncertain => "不确定",
        AgentMode::Disconnected => "没连上",
    }
}

fn normalize_harness(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "claude-code" | "claude_code" => "claude".to_string(),
        "openai-codex" | "codex-cli" => "codex".to_string(),
        "deepseek-harness" | "dsh" => "deepseek".to_string(),
        "" => "agent".to_string(),
        _ => lower,
    }
}

fn merge_terminal(dst: &mut TerminalTarget, src: TerminalTarget) {
    if src.kind != TerminalKind::Unknown {
        dst.kind = src.kind;
    }
    if src.hwnd.is_some() {
        dst.hwnd = src.hwnd;
    }
    if src.pid.is_some() {
        dst.pid = src.pid;
    }
    if src.wt_session.is_some() {
        dst.wt_session = src.wt_session;
    }
    if src.tab_title.is_some() {
        dst.tab_title = src.tab_title;
    }
    if src.pane_id.is_some() {
        dst.pane_id = src.pane_id;
    }
    if src.cwd.is_some() {
        dst.cwd = src.cwd;
    }
    if src.resume_cmd.is_some() {
        dst.resume_cmd = src.resume_cmd;
    }
}

fn slugify(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else if c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!("proj-{}", &Uuid::new_v4().to_string()[..6])
    } else {
        trimmed
    }
}

fn strip_unc_prefix(s: &str) -> String {
    s.strip_prefix(r"\\?\").unwrap_or(s).to_string()
}

fn format_elapsed(now: DateTime<Utc>, start: DateTime<Utc>) -> String {
    let mins = (now - start).num_minutes().max(0);
    if mins < 1 {
        "刚刚".to_string()
    } else if mins < 60 {
        format!("{} 分钟", mins)
    } else {
        format!("{} 小时", mins / 60)
    }
}

fn format_short_ago(now: DateTime<Utc>, at: DateTime<Utc>) -> String {
    let mins = (now - at).num_minutes().max(0);
    if mins < 1 {
        "刚刚".to_string()
    } else if mins < 60 {
        format!("{}′", mins)
    } else {
        format!("{}h", mins / 60)
    }
}

fn apply_subagent_update(parent: &mut AgentSession, ev: &AttentionEvent, harness: &str) {
    let sub_id = if ev.session_id.is_empty() {
        format!("sub-{}", parent.subs.len() + 1)
    } else {
        ev.session_id.clone()
    };
    if parent.subs.iter().any(|s| s.id == sub_id && s.updated_at > ev.timestamp) {
        return;
    }
    if ev.subagent_done {
        parent.subs.retain(|s| s.id != sub_id);
    } else {
        let sub_label = ev
            .label
            .as_deref()
            .or(ev.short.as_deref())
            .map(|s| clip_text(s, 26))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "子任务".to_string());
        if let Some(existing) = parent.subs.iter_mut().find(|s| s.id == sub_id) {
            existing.mode = ev.mode;
            existing.label = sub_label;
            existing.updated_at = ev.timestamp;
        } else {
            parent.subs.push(SubAgent {
                id: sub_id,
                harness: harness.to_string(),
                mode: ev.mode,
                label: sub_label,
                updated_at: ev.timestamp,
            });
        }
    }
    // Child traffic must not extend a finished parent's lifetime.
    if parent.mode.is_active() {
        parent.updated_at = parent.updated_at.max(ev.timestamp);
    }
    if has_wait(parent) { parent.leaving = false; }
}

fn collect_recent_files(
    dir: &Path,
    cutoff: std::time::SystemTime,
    suffix: &str,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() { continue; }
        if kind.is_dir() {
            collect_recent_files(&p, cutoff, suffix, out);
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if name.to_ascii_lowercase().ends_with(suffix) {
                if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                    if mtime >= cutoff {
                        out.push(p);
                    }
                }
            }
        }
    }
}

pub(crate) fn read_first_codex_meta(path: &Path) -> Option<crate::adapters::codex::CodexSessionMeta> {
    use std::io::{BufRead, BufReader};
    let f = fs::File::open(path).ok()?;
    let reader = BufReader::new(f);
    for line in reader.lines().take(5).flatten() {
        if let Some(m) = crate::adapters::codex::parse_rollout_meta(&line) {
            return Some(m);
        }
    }
    None
}

fn read_bindings_file(path: &Path) -> Result<Vec<SessionBinding>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let trimmed = text.trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(file) = serde_json::from_str::<BindingsFile>(trimmed) {
        return Ok(file.bindings);
    }
    if let Ok(list) = serde_json::from_str::<Vec<SessionBinding>>(trimmed) {
        return Ok(list);
    }
    Ok(Vec::new())
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(T::default());
    }
    Ok(serde_json::from_str(&text).unwrap_or_default())
}

fn write_json_atomic<T: Serialize>(path: &Path, val: &T) -> Result<()> {
    let data = serde_json::to_string_pretty(val)?;
    crate::paths::write_file_atomic(path, data.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ignores_unregistered_projects_and_sorts_by_attention() {
        let dir = tempdir().unwrap();
        let mut store = IslandStore::load(dir.path().to_path_buf(), 19876).unwrap();

        let p1_dir = dir.path().join("billing");
        let p2_dir = dir.path().join("crawler");
        fs::create_dir_all(&p1_dir).unwrap();
        fs::create_dir_all(&p2_dir).unwrap();

        store
            .register_project(RegisterProjectRequest {
                path: p1_dir.to_string_lossy().to_string(),
                name: Some("billing".into()),
                desc: Some("收费后台".into()),
                color: None,
                harness: None,
            })
            .unwrap();
        store
            .register_project(RegisterProjectRequest {
                path: p2_dir.to_string_lossy().to_string(),
                name: Some("crawler".into()),
                desc: Some("爬虫".into()),
                color: None,
                harness: None,
            })
            .unwrap();

        // Unregistered project must be ignored
        let accepted = store.apply_event(AttentionEvent {
            session_id: "s0".into(),
            project_id: None,
            cwd: Some(dir.path().join("random-tmp").to_string_lossy().to_string()),
            harness: "claude".into(),
            mode: AgentMode::Wait,
            short: Some("应该被忽略".into()),
            label: None,
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        });
        assert!(!accepted);

        // Crawler working, billing waiting -> billing must sort first (score 0 < score 1)
        assert!(store.apply_event(AttentionEvent {
            session_id: "c1".into(),
            project_id: None,
            cwd: Some(p2_dir.to_string_lossy().to_string()),
            harness: "deepseek".into(),
            mode: AgentMode::Hop,
            short: Some("跑测试".into()),
            label: Some("跑集成测试".into()),
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        }));
        assert!(store.apply_event(AttentionEvent {
            session_id: "b1".into(),
            project_id: None,
            cwd: Some(p1_dir.to_string_lossy().to_string()),
            harness: "claude".into(),
            mode: AgentMode::Wait,
            short: Some("想删迁移目录".into()),
            label: Some("想删除 migrations 目录".into()),
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        }));

        let snap = store.snapshot(Utc::now(), true);
        assert_eq!(snap.projects.len(), 2);
        assert_eq!(snap.projects[0].name, "billing");
        assert_eq!(snap.projects[0].score, 0);
        assert_eq!(snap.projects[1].name, "crawler");
        assert_eq!(snap.projects[1].score, 1);
        assert!(snap.alert.is_some());
        assert_eq!(snap.alert.unwrap().project_id, "billing");
    }

    #[test]
    fn dead_pid_and_stale_active_never_lie_as_working() {
        let dir = tempdir().unwrap();
        let mut store = IslandStore::load(dir.path().to_path_buf(), 19876).unwrap();
        let p_dir = dir.path().join("repo");
        fs::create_dir_all(&p_dir).unwrap();
        store
            .register_project(RegisterProjectRequest {
                path: p_dir.to_string_lossy().to_string(),
                name: Some("repo".into()),
                desc: None,
                color: None,
                harness: None,
            })
            .unwrap();

        let old = Utc::now() - Duration::minutes(15);
        store.apply_event(AttentionEvent {
            session_id: "stale".into(),
            project_id: Some("repo".into()),
            cwd: None,
            harness: "codex".into(),
            mode: AgentMode::Hop,
            short: Some("跑脚本".into()),
            label: None,
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: old,
        });
        store.apply_event(AttentionEvent {
            session_id: "dead".into(),
            project_id: Some("repo".into()),
            cwd: None,
            harness: "claude".into(),
            mode: AgentMode::Hop,
            short: Some("编代码".into()),
            label: None,
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: Some(TerminalTarget {
                pid: Some(999999),
                ..Default::default()
            }),
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        });

        let changed = store.reconcile_staleness(Utc::now(), |_pid| false);
        assert!(changed);
        let snap = store.snapshot(Utc::now(), true);
        let modes: HashMap<String, AgentMode> = snap.projects[0]
            .agents
            .iter()
            .map(|a| (a.id.clone(), a.mode))
            .collect();
        assert_eq!(modes.get("stale"), Some(&AgentMode::Uncertain));
        assert_eq!(modes.get("dead"), Some(&AgentMode::Disconnected));
    }

    #[test]
    fn prunes_done_todos_from_previous_day_and_retires_seen_done_agents() {
        let dir = tempdir().unwrap();
        let mut store = IslandStore::load(dir.path().to_path_buf(), 19876).unwrap();
        let p_dir = dir.path().join("app");
        fs::create_dir_all(&p_dir).unwrap();
        store
            .register_project(RegisterProjectRequest {
                path: p_dir.to_string_lossy().to_string(),
                name: Some("app".into()),
                desc: None,
                color: None,
                harness: None,
            })
            .unwrap();

        let t1 = store.add_todo("昨天的事", Some("app".into())).unwrap().unwrap();
        store.todos[0].done = true;
        store.todos[0].done_at = Some(Utc::now() - Duration::days(2));
        let _t2 = store.add_todo("今天的事", Some("app".into())).unwrap().unwrap();
        assert!(store.prune_old_done_todos(Utc::now()));
        assert_eq!(store.todos.len(), 1);
        assert_ne!(store.todos[0].id, t1.id);

        store.apply_event(AttentionEvent {
            session_id: "s1".into(),
            project_id: Some("app".into()),
            cwd: None,
            harness: "claude".into(),
            mode: AgentMode::Sleep,
            short: Some("做完了".into()),
            label: Some("全部测试通过".into()),
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: None,
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        });
        let keys = store.mark_project_seen("app");
        assert_eq!(keys.len(), 1);
        store.finish_leaving(&keys);
        let snap = store.snapshot(Utc::now(), true);
        assert_eq!(snap.projects[0].score, 3);
        assert_eq!(snap.projects[0].note, "空闲");

        // Verify passive todo CRUD & move/delete remain intact and ZERO reminder fields exist in snapshot JSON
        let loose = store.add_todo("随手记一条", None).unwrap().unwrap();
        assert!(store.move_todo(&loose.id, Some("app".into())).unwrap());
        assert!(store.delete_todo(&loose.id).unwrap());
        let json_str = serde_json::to_string(&store.snapshot(Utc::now(), true)).unwrap();
        assert!(!json_str.contains("quiet_loose_hint"));
        assert!(!json_str.contains("todo_hint"));
    }

    #[test]
    fn watcher_never_downgrades_live_hook_wait_and_orphan_subagents_are_ignored() {
        let dir = tempdir().unwrap();
        let mut store = IslandStore::load(dir.path().to_path_buf(), 19876).unwrap();
        let p_dir = dir.path().join("app");
        fs::create_dir_all(&p_dir).unwrap();
        store
            .register_project(RegisterProjectRequest {
                path: p_dir.to_string_lossy().to_string(),
                name: Some("app".into()),
                desc: None,
                color: None,
                harness: None,
            })
            .unwrap();

        let now = Utc::now();
        // Live hook reports Wait
        assert!(store.apply_event(AttentionEvent {
            session_id: "s1".into(),
            project_id: Some("app".into()),
            cwd: None,
            harness: "claude".into(),
            mode: AgentMode::Wait,
            short: Some("等你确认".into()),
            label: Some("请求确认删除".into()),
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: Some("hook".into()),
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: now,
        }));

        // Delayed watcher event tries to emit Hop -> MUST be rejected!
        assert!(!store.apply_event(AttentionEvent {
            session_id: "s1".into(),
            project_id: Some("app".into()),
            cwd: None,
            harness: "claude".into(),
            mode: AgentMode::Hop,
            short: Some("跑命令".into()),
            label: None,
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: Some("watcher".into()),
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: now + Duration::seconds(1),
        }));

        // Orphan subagent with unknown parent -> MUST be ignored
        assert!(!store.apply_event(AttentionEvent {
            session_id: "sub-orphan".into(),
            project_id: Some("app".into()),
            cwd: None,
            harness: "claude".into(),
            mode: AgentMode::Hop,
            short: Some("孤儿子任务".into()),
            label: None,
            traj_text: None,
            parent_session_id: Some("missing-parent".into()),
            subagent_done: false,
            terminal: None,
            source: Some("hook".into()),
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: now + Duration::seconds(2),
        }));

        let snap = store.snapshot(now + Duration::seconds(2), true);
        assert_eq!(snap.projects[0].agents.len(), 1);
        assert_eq!(snap.projects[0].agents[0].mode, AgentMode::Wait);
        assert!(snap.alert.is_some());
    }
}
