use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const SESSION_VERSION: u32 = 1;
pub const PERSISTENCE_DIR_NAME: &str = "ghostdeck";
pub const SESSION_FILE_NAME: &str = "session.json";
pub const LEGACY_WORKSPACES_FILE_NAME: &str = "workspaces.json";
pub const DEFAULT_SIDEBAR_WIDTH: i32 = 220;
pub const DEFAULT_WINDOW_WIDTH: i32 = 1400;
pub const DEFAULT_WINDOW_HEIGHT: i32 = 900;
pub const DEFAULT_SPLIT_RATIO: f64 = 0.5;
const MIN_SPLIT_RATIO: f64 = 0.02;
const MAX_SPLIT_RATIO: f64 = 0.98;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLoadSource {
    Canonical,
    Legacy,
    Empty,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSession {
    pub state: AppSessionState,
    pub source: SessionLoadSource,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SidebarState {
    #[serde(default = "default_sidebar_visible")]
    pub visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub width: i32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct AppSessionState {
    #[serde(default = "default_session_version")]
    pub version: u32,
    #[serde(default)]
    pub active_workspace_index: usize,
    #[serde(default = "default_top_bar_visible")]
    pub top_bar_visible: bool,
    #[serde(default)]
    pub sidebar: SidebarState,
    #[serde(default)]
    pub window: WindowState,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct WindowState {
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
    pub fullscreened: bool,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct WorkspaceState {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub folder_path: Option<String>,
    pub layout: LayoutNodeState,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayoutNodeState {
    Pane(PaneState),
    Split(SplitState),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct SplitState {
    pub orientation: SplitOrientation,
    #[serde(default = "default_split_ratio")]
    pub ratio: f64,
    pub start: Box<LayoutNodeState>,
    pub end: Box<LayoutNodeState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SplitOrientation {
    Horizontal,
    Vertical,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct PaneState {
    #[serde(default)]
    pub pane_id: Option<u32>,
    #[serde(default)]
    pub active_tab_id: Option<String>,
    #[serde(default)]
    pub tabs: Vec<TabState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct TabState {
    pub id: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    /// Last terminal title, shown again when the tab's agent is restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(
        default,
        alias = "last_input_at",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_activity_at: Option<i64>,
    #[serde(default)]
    pub unread: bool,
    #[serde(flatten)]
    pub content: TabContentState,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RestorableAgentKind {
    Claude,
    Codex,
    OpenCode,
    Gemini,
    Antigravity,
}

impl RestorableAgentKind {
    fn fallback_executable(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Antigravity => "agy",
        }
    }

    fn store_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Antigravity => "agy",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct AgentLaunchCommandState {
    pub executable: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub captured_at: Option<f64>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct RestorableAgentState {
    pub kind: RestorableAgentKind,
    pub session_id: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub launch_command: Option<AgentLaunchCommandState>,
    #[serde(default)]
    pub restore_on_startup: bool,
}

impl RestorableAgentState {
    /// The command to type into a fresh shell, and the directory to start it in.
    pub fn resume_command(&self) -> Option<(String, Option<String>)> {
        if !self.restore_on_startup {
            return None;
        }
        let launch = self.launch_command.as_ref();
        let cwd = self.cwd.as_deref().and_then(normalized_str).or_else(|| {
            launch
                .and_then(|launch| launch.cwd.as_deref())
                .and_then(normalized_str)
        });
        // Startup scripts can cd elsewhere, so the shell's initial directory
        // isn't enough. `&&` also refuses to resume if the directory is gone.
        build_resume_command(self.kind, &self.session_id, launch).map(|command| {
            let command = cwd
                .as_deref()
                .map(|cwd| format!("cd {} && {command}", shell_word(cwd)))
                .unwrap_or(command);
            (command, cwd)
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "tab_kind", rename_all = "snake_case")]
pub enum TabContentState {
    Terminal {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        agent: Option<RestorableAgentState>,
        #[serde(default)]
        tree: Option<Box<TerminalTreeState>>,
        #[serde(default)]
        active_leaf_id: Option<String>,
    },
    /// Accepted only while reading sessions created before browser removal.
    Browser {
        #[serde(default)]
        uri: Option<String>,
    },
    Keybinds {},
    Settings {},
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalTreeState {
    Leaf(Box<TerminalLeafState>),
    Split(TerminalSplitState),
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct TerminalLeafState {
    #[serde(default)]
    pub leaf_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_surface_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub agent: Option<RestorableAgentState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct TerminalSplitState {
    pub orientation: SplitOrientation,
    #[serde(default = "default_split_ratio")]
    pub ratio: f64,
    pub start: Box<TerminalTreeState>,
    pub end: Box<TerminalTreeState>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LegacySavedWorkspace {
    pub name: String,
    pub favorite: bool,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub folder_path: Option<String>,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            visible: default_sidebar_visible(),
            width: default_sidebar_width(),
            compact: false,
        }
    }
}

impl Default for AppSessionState {
    fn default() -> Self {
        Self {
            version: default_session_version(),
            active_workspace_index: 0,
            top_bar_visible: default_top_bar_visible(),
            sidebar: SidebarState::default(),
            window: WindowState::default(),
            workspaces: Vec::new(),
        }
    }
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            maximized: false,
            fullscreened: false,
        }
    }
}

impl PaneState {
    pub fn fallback(working_directory: Option<&str>) -> Self {
        let tab = TabState::terminal(default_tab_id("terminal"), working_directory);
        Self {
            pane_id: None,
            active_tab_id: Some(tab.id.clone()),
            tabs: vec![tab],
        }
    }
}

impl TabState {
    pub fn terminal(id: impl Into<String>, cwd: Option<&str>) -> Self {
        Self {
            id: id.into(),
            custom_name: None,
            title: None,
            started_at: None,
            last_activity_at: None,
            unread: false,
            content: TabContentState::Terminal {
                cwd: cwd.map(|value| value.to_string()),
                agent: None,
                tree: Some(Box::new(TerminalTreeState::single_leaf(cwd, None))),
                active_leaf_id: Some(default_terminal_leaf_id()),
            },
        }
    }
}

impl TerminalTreeState {
    pub fn single_leaf(cwd: Option<&str>, agent: Option<RestorableAgentState>) -> Self {
        Self::Leaf(Box::new(TerminalLeafState {
            leaf_id: Some(default_terminal_leaf_id()),
            creator_surface_id: None,
            cwd: cwd.map(|value| value.to_string()),
            agent,
        }))
    }

    fn first_leaf_id(&self) -> Option<String> {
        match self {
            Self::Leaf(leaf) => leaf
                .leaf_id
                .clone()
                .or_else(|| Some(default_terminal_leaf_id())),
            Self::Split(split) => split.start.first_leaf_id(),
        }
    }

    fn active_leaf(&self, active_leaf_id: Option<&str>) -> Option<&TerminalLeafState> {
        match self {
            Self::Leaf(leaf) => Some(leaf),
            Self::Split(split) => self
                .find_leaf(active_leaf_id.unwrap_or_default())
                .or_else(|| split.start.active_leaf(active_leaf_id))
                .or_else(|| split.end.active_leaf(active_leaf_id)),
        }
    }

    fn find_leaf(&self, leaf_id: &str) -> Option<&TerminalLeafState> {
        match self {
            Self::Leaf(leaf) => (leaf.leaf_id.as_deref() == Some(leaf_id)).then_some(leaf),
            Self::Split(split) => split
                .start
                .find_leaf(leaf_id)
                .or_else(|| split.end.find_leaf(leaf_id)),
        }
    }

    fn for_each_leaf_mut(&mut self, visit: &mut dyn FnMut(&mut TerminalLeafState)) {
        match self {
            Self::Leaf(leaf) => visit(leaf),
            Self::Split(split) => {
                split.start.for_each_leaf_mut(visit);
                split.end.for_each_leaf_mut(visit);
            }
        }
    }

    fn normalize(&mut self, seen_leaf_ids: &mut HashSet<String>) {
        match self {
            Self::Leaf(leaf) => {
                let mut leaf_id = leaf
                    .leaf_id
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(default_terminal_leaf_id);
                ensure_unique_id(&mut leaf_id, seen_leaf_ids, "leaf");
                leaf.leaf_id = Some(leaf_id);
            }
            Self::Split(split) => {
                split.ratio = clamp_split_ratio(split.ratio);
                split.start.normalize(seen_leaf_ids);
                split.end.normalize(seen_leaf_ids);
            }
        }
    }
}

fn ensure_unique_id(id: &mut String, seen: &mut HashSet<String>, fallback_prefix: &str) {
    let base = id
        .trim()
        .split_once(':')
        .map(|(_, tail)| tail)
        .unwrap_or(id.trim())
        .trim();
    let base = if base.is_empty() {
        fallback_prefix
    } else {
        base
    };
    if seen.insert(base.to_string()) {
        *id = base.to_string();
        return;
    }
    let prefix = base
        .rsplit_once('-')
        .and_then(|(prefix, suffix)| suffix.parse::<usize>().ok().map(|_| prefix))
        .unwrap_or(base);
    let mut next = 0;
    loop {
        let candidate = format!("{prefix}-{next}");
        if seen.insert(candidate.clone()) {
            *id = candidate;
            return;
        }
        next += 1;
    }
}

pub fn persistence_dir() -> PathBuf {
    if let Some(data_dir) = dirs::data_dir() {
        return data_dir.join(PERSISTENCE_DIR_NAME);
    }

    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share").join(PERSISTENCE_DIR_NAME)
}

pub fn canonical_session_path_in(dir: &Path) -> PathBuf {
    dir.join(SESSION_FILE_NAME)
}

pub fn legacy_workspaces_path_in(dir: &Path) -> PathBuf {
    dir.join(LEGACY_WORKSPACES_FILE_NAME)
}

pub fn load_session() -> LoadedSession {
    load_session_from_dir(&persistence_dir())
}

pub fn load_session_from_dir(dir: &Path) -> LoadedSession {
    let canonical_path = canonical_session_path_in(dir);
    if canonical_path.exists() {
        let state = fs::read_to_string(&canonical_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<AppSessionState>(&raw).ok())
            .map(normalize_session)
            .unwrap_or_default();
        return LoadedSession {
            state,
            source: SessionLoadSource::Canonical,
        };
    }

    let legacy_path = legacy_workspaces_path_in(dir);
    if legacy_path.exists() {
        let state = fs::read_to_string(&legacy_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<LegacySavedWorkspace>>(&raw).ok())
            .map(AppSessionState::from_legacy)
            .unwrap_or_default();
        return LoadedSession {
            state,
            source: SessionLoadSource::Legacy,
        };
    }

    LoadedSession {
        state: AppSessionState::default(),
        source: SessionLoadSource::Empty,
    }
}

pub fn save_session_atomic(state: &AppSessionState) -> io::Result<PathBuf> {
    save_session_atomic_in(&persistence_dir(), state)
}

pub fn save_session_atomic_in(dir: &Path, state: &AppSessionState) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = canonical_session_path_in(dir);
    // Write to a sibling temp file first so a crash never leaves a truncated canonical session.
    let temp_path = temp_session_path(&path);
    let normalized = normalize_session(state.clone());
    let json = serde_json::to_vec_pretty(&normalized)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(&temp_path, json)?;
    fs::rename(&temp_path, &path)?;
    Ok(path)
}

pub fn clamp_split_ratio(ratio: f64) -> f64 {
    if !ratio.is_finite() {
        return DEFAULT_SPLIT_RATIO;
    }
    ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
}

pub fn split_ratio_from_position(position: i32, total_size: i32) -> f64 {
    if total_size <= 0 {
        return DEFAULT_SPLIT_RATIO;
    }
    clamp_split_ratio(position as f64 / total_size as f64)
}

pub fn snapshot_split_ratio(position: i32, total_size: i32, stored_ratio: Option<f64>) -> f64 {
    if total_size <= 0 {
        return stored_ratio
            .map(clamp_split_ratio)
            .unwrap_or(DEFAULT_SPLIT_RATIO);
    }
    split_ratio_from_position(position, total_size)
}

pub fn split_position_from_ratio(ratio: f64, total_size: i32) -> i32 {
    if total_size <= 0 {
        return 0;
    }
    (clamp_split_ratio(ratio) * total_size as f64).round() as i32
}

pub fn normalize_session(mut state: AppSessionState) -> AppSessionState {
    state.version = SESSION_VERSION;
    state.sidebar.width = state.sidebar.width.max(DEFAULT_SIDEBAR_WIDTH);
    if state.window.width <= 0 {
        state.window.width = DEFAULT_WINDOW_WIDTH;
    }
    if state.window.height <= 0 {
        state.window.height = DEFAULT_WINDOW_HEIGHT;
    }
    if state.workspaces.is_empty() {
        state.active_workspace_index = 0;
    } else if state.active_workspace_index >= state.workspaces.len() {
        state.active_workspace_index = state.workspaces.len() - 1;
    }
    for workspace in &mut state.workspaces {
        if matches!(workspace.layout, LayoutNodeState::Split(_)) {
            let mut pending = vec![std::mem::replace(
                &mut workspace.layout,
                LayoutNodeState::Pane(PaneState::fallback(None)),
            )];
            let mut merged = PaneState {
                pane_id: None,
                active_tab_id: None,
                tabs: Vec::new(),
            };
            while let Some(node) = pending.pop() {
                match node {
                    LayoutNodeState::Pane(pane) => {
                        if merged.pane_id.is_none() {
                            merged.pane_id = pane.pane_id;
                        }
                        if merged.active_tab_id.is_none() {
                            merged.active_tab_id = pane.active_tab_id;
                        }
                        merged.tabs.extend(pane.tabs);
                    }
                    LayoutNodeState::Split(split) => {
                        pending.push(*split.end);
                        pending.push(*split.start);
                    }
                }
            }
            workspace.layout = LayoutNodeState::Pane(merged);
        }
        normalize_layout(
            &mut workspace.layout,
            workspace
                .folder_path
                .as_deref()
                .or(workspace.cwd.as_deref()),
        );
    }
    state
}

pub fn normalize_layout(layout: &mut LayoutNodeState, working_directory: Option<&str>) {
    match layout {
        LayoutNodeState::Pane(pane) => {
            pane.tabs
                .retain(|tab| !matches!(tab.content, TabContentState::Browser { .. }));
            if pane.tabs.is_empty() {
                *pane = PaneState::fallback(working_directory);
                return;
            }
            let mut seen_tab_ids = HashSet::new();
            for tab in &mut pane.tabs {
                ensure_unique_id(&mut tab.id, &mut seen_tab_ids, "tab");
                if let TabContentState::Terminal {
                    cwd,
                    agent,
                    tree,
                    active_leaf_id,
                } = &mut tab.content
                {
                    if tree.is_none() {
                        *tree = Some(Box::new(TerminalTreeState::single_leaf(
                            cwd.as_deref().or(working_directory),
                            agent.clone(),
                        )));
                    }
                    if let Some(tree) = tree.as_deref_mut() {
                        tree.normalize(&mut HashSet::new());
                        if active_leaf_id.is_none()
                            || tree
                                .find_leaf(active_leaf_id.as_deref().unwrap_or_default())
                                .is_none()
                        {
                            *active_leaf_id = tree.first_leaf_id();
                        }
                        if let Some(active_leaf) = tree.active_leaf(active_leaf_id.as_deref()) {
                            *cwd = active_leaf.cwd.clone();
                            *agent = active_leaf.agent.clone();
                        }
                    }
                }
            }
            let mut active_exists = false;
            for tab in &pane.tabs {
                if pane.active_tab_id.as_deref() == Some(tab.id.as_str()) {
                    active_exists = true;
                    break;
                }
            }
            if !active_exists {
                pane.active_tab_id = pane.tabs.first().map(|tab| tab.id.clone());
            }
        }
        LayoutNodeState::Split(split) => {
            split.ratio = clamp_split_ratio(split.ratio);
            normalize_layout(&mut split.start, working_directory);
            normalize_layout(&mut split.end, working_directory);
        }
    }
}

impl AppSessionState {
    pub fn from_legacy(workspaces: Vec<LegacySavedWorkspace>) -> Self {
        let workspaces = workspaces
            .into_iter()
            .map(|workspace| {
                let working_directory = workspace
                    .folder_path
                    .as_deref()
                    .or(workspace.cwd.as_deref());
                let tab = TabState::terminal(default_tab_id("legacy-terminal"), working_directory);
                WorkspaceState {
                    id: None,
                    name: workspace.name,
                    favorite: workspace.favorite,
                    cwd: workspace.cwd,
                    folder_path: workspace.folder_path,
                    // Legacy files only knew "workspace exists"; rehydrate a fresh terminal at the
                    // last known directory instead of pretending process state can be restored.
                    layout: LayoutNodeState::Pane(PaneState {
                        active_tab_id: Some(tab.id.clone()),
                        pane_id: None,
                        tabs: vec![tab],
                    }),
                }
            })
            .collect();
        normalize_session(Self {
            workspaces,
            ..Self::default()
        })
    }
}

#[derive(serde::Deserialize)]
struct HookSessionRecord {
    #[serde(default)]
    exited_at: Option<f64>,
    #[serde(default)]
    idle: bool,
    #[serde(default)]
    pid: Option<u32>,
    session_id: String,
    workspace_id: String,
    surface_id: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    launch_command: Option<AgentLaunchCommandState>,
    updated_at: f64,
}

#[derive(serde::Deserialize)]
struct HookSessionFile {
    #[serde(default)]
    sessions: BTreeMap<String, HookSessionRecord>,
}

type IndexedAgent = Option<(RestorableAgentState, f64)>;

#[derive(Clone, Debug, Default)]
pub struct RestorableAgentIndex {
    by_surface: HashMap<(String, String), (RestorableAgentState, f64)>,
    by_any_workspace_surface: HashMap<String, IndexedAgent>,
    by_workspace_tab_leaf: HashMap<(String, String, Option<String>), IndexedAgent>,
    /// Keyed by (tab, leaf) for layouts that lost their pane id. A record
    /// only ever matches its own leaf: falling back to "any record in the
    /// tab" resumed one session in every split of that tab.
    by_tab_leaf: HashMap<(String, Option<String>), IndexedAgent>,
}

fn hook_session_files(
    dir: &Path,
) -> impl Iterator<Item = (RestorableAgentKind, HookSessionFile)> + '_ {
    [
        RestorableAgentKind::Claude,
        RestorableAgentKind::Codex,
        RestorableAgentKind::OpenCode,
        RestorableAgentKind::Gemini,
        RestorableAgentKind::Antigravity,
    ]
    .into_iter()
    .filter_map(|kind| {
        let path = dir.join(format!("{}-hook-sessions.json", kind.store_name()));
        let raw = fs::read_to_string(path).ok()?;
        Some((kind, serde_json::from_str(&raw).ok()?))
    })
}

impl HookSessionRecord {
    /// Some agents can't report quitting (agy, or any agent that crashed or was
    /// killed): a recorded process that's gone means the agent isn't running.
    /// A restored agy or Codex reports its pid only on its next prompt, so
    /// until then look for the agent among the surface's processes.
    fn process_alive(&self, kind: RestorableAgentKind) -> Option<bool> {
        if let Some(pid) = self.pid {
            return Some(Path::new(&format!("/proc/{pid}")).exists());
        }
        let surface_env = format!("GHOSTDECK_SURFACE_ID={}", self.surface_id);
        let processes = fs::read_dir("/proc").ok()?.flatten();
        Some(processes.into_iter().any(|entry| {
            let dir = entry.path();
            let runs_agent = fs::read(dir.join("cmdline")).is_ok_and(|raw| {
                raw.split(|byte| *byte == 0)
                    .take(2)
                    .filter_map(|arg| Path::new(std::str::from_utf8(arg).ok()?).file_name())
                    .any(|name| name.to_string_lossy().contains(kind.store_name()))
            });
            runs_agent
                && fs::read(dir.join("environ")).is_ok_and(|env| {
                    env.split(|byte| *byte == 0)
                        .any(|var| var == surface_env.as_bytes())
                })
        }))
    }
}

/// Surfaces whose agent is alive and waiting for a prompt: closing them
/// interrupts nothing, so they don't need a close warning.
pub fn idle_agent_surface_ids() -> HashSet<String> {
    let dir = agent_hook_state_dir();
    hook_session_files(&dir)
        .flat_map(|(kind, file)| {
            file.sessions
                .into_values()
                .map(move |record| (kind, record))
        })
        .filter(|(kind, record)| {
            record.idle && record.exited_at.is_none() && record.process_alive(*kind) == Some(true)
        })
        .map(|(_, record)| record.surface_id)
        .collect()
}

/// Called when a command finishes in a terminal: if the agent there had
/// quit (or died) before that command started, the user moved on, so stop
/// restoring it. The CLI owns the hook store, so ask it to drop the record.
/// The agent's own command started before its last report, so it never counts.
pub fn forget_exited_agent(workspace_id: &str, surface_id: &str, command_started_at: f64) {
    send_hook_event("cleanup", |kind, record| {
        record.workspace_id == workspace_id
            && record.surface_id == surface_id
            && match record.exited_at {
                Some(at) => at < command_started_at,
                None => {
                    record.updated_at < command_started_at
                        && record.process_alive(kind) == Some(false)
                }
            }
    });
}

/// Called on window close: a command still running where the user quit an
/// agent (or it died) means they moved on, even though it hasn't finished yet.
pub fn forget_exited_agents_on(surface_ids: &HashSet<String>) {
    send_hook_event("cleanup", |kind, record| {
        surface_ids.contains(&record.surface_id)
            && (record.exited_at.is_some() || record.process_alive(kind) == Some(false))
    });
}

/// Called when restoring a session: it's running again, under a new process
/// that some agents (Codex, agy) only report on the next prompt.
pub fn mark_agent_resumed(session_id: &str) {
    send_hook_event("restore-resume", |_, record| {
        record.session_id == session_id
    });
}

fn send_hook_event(event: &str, matches: impl Fn(RestorableAgentKind, &HookSessionRecord) -> bool) {
    for (kind, file) in hook_session_files(&agent_hook_state_dir()) {
        for record in file
            .sessions
            .values()
            .filter(|record| matches(kind, record))
        {
            let payload = serde_json::json!({
                "session_id": record.session_id,
                "hook_event_name": event,
            });
            let child = std::process::Command::new(ghostdeck_cli_executable())
                .args(["--json", "hooks", kind.store_name(), event])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            match child {
                Ok(mut child) => {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ =
                            std::io::Write::write_all(&mut stdin, payload.to_string().as_bytes());
                    }
                    std::thread::spawn(move || child.wait());
                }
                Err(error) => eprintln!("ghostdeck: failed to update agent session: {error}"),
            }
        }
    }
}

impl RestorableAgentIndex {
    pub fn load() -> Self {
        Self::load_from_dir(&agent_hook_state_dir())
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let mut index = Self::default();
        for (kind, file) in hook_session_files(dir) {
            for record in file.sessions.values() {
                let Some(session_id) = normalized_str(&record.session_id) else {
                    continue;
                };
                let Some(workspace_id) = normalized_str(&record.workspace_id) else {
                    continue;
                };
                let Some(surface_id) = normalized_str(&record.surface_id) else {
                    continue;
                };
                let mut parts = surface_id.splitn(3, ':');
                let _pane_id = parts.next();
                let tab_id = parts.next().map(str::to_owned);
                let leaf_id = parts.next().map(str::to_owned);
                let key = (workspace_id, surface_id);
                if index
                    .by_surface
                    .get(&key)
                    .is_some_and(|(_, updated_at)| *updated_at > record.updated_at)
                {
                    continue;
                }
                let candidate = (
                    RestorableAgentState {
                        kind,
                        session_id,
                        cwd: record.cwd.clone(),
                        launch_command: record.launch_command.clone(),
                        restore_on_startup: true,
                    },
                    record.updated_at,
                );
                index.by_surface.insert(key.clone(), candidate.clone());
                match index.by_any_workspace_surface.entry(key.1) {
                    Entry::Vacant(entry) => {
                        entry.insert(Some(candidate.clone()));
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(None);
                    }
                }
                if let Some(tab_id) = tab_id {
                    match index.by_workspace_tab_leaf.entry((
                        key.0.clone(),
                        tab_id.clone(),
                        leaf_id.clone(),
                    )) {
                        Entry::Vacant(entry) => {
                            entry.insert(Some(candidate.clone()));
                        }
                        Entry::Occupied(mut entry) => {
                            entry.insert(None);
                        }
                    }
                    match index.by_tab_leaf.entry((tab_id, leaf_id)) {
                        Entry::Vacant(entry) => {
                            entry.insert(Some(candidate.clone()));
                        }
                        Entry::Occupied(mut entry) => {
                            entry.insert(None);
                        }
                    }
                }
            }
        }
        index
    }

    pub fn agent_for_surface(
        &self,
        workspace_id: &str,
        pane_id: Option<u32>,
        tab_id: &str,
        leaf_id: Option<&str>,
    ) -> Option<RestorableAgentState> {
        let surface_id = pane_id.map(|pane_id| match leaf_id {
            Some(leaf_id) if !leaf_id.is_empty() => format!("{pane_id}:{tab_id}:{leaf_id}"),
            _ => format!("{pane_id}:{tab_id}"),
        });
        surface_id
            .as_ref()
            .and_then(|surface_id| {
                self.by_surface
                    .get(&(workspace_id.to_string(), surface_id.clone()))
                    .or_else(|| {
                        self.by_any_workspace_surface
                            .get(surface_id)
                            .and_then(|candidate| candidate.as_ref())
                    })
            })
            .or_else(|| {
                self.by_workspace_tab_leaf
                    .get(&(
                        workspace_id.to_string(),
                        tab_id.to_string(),
                        leaf_id.map(str::to_owned),
                    ))
                    .and_then(|candidate| candidate.as_ref())
            })
            .or_else(|| {
                // Legacy records without a leaf belong to the tab's first leaf.
                let legacy = leaf_id.is_none_or(|leaf| leaf == default_terminal_leaf_id());
                [Some(leaf_id), legacy.then_some(None)]
                    .into_iter()
                    .flatten()
                    .find_map(|leaf| {
                        self.by_tab_leaf
                            .get(&(tab_id.to_string(), leaf.map(str::to_owned)))
                            .and_then(|candidate| candidate.as_ref())
                    })
            })
            .map(|(agent, _)| agent.clone())
    }
}

pub fn attach_restorable_agents_to_layout(
    layout: &mut LayoutNodeState,
    workspace_id: &str,
    index: &RestorableAgentIndex,
) {
    match layout {
        LayoutNodeState::Pane(pane) => {
            for tab in &mut pane.tabs {
                if let TabContentState::Terminal {
                    agent,
                    tree,
                    active_leaf_id,
                    ..
                } = &mut tab.content
                {
                    if let Some(tree) = tree.as_deref_mut() {
                        // The hook store is the single source of truth: a
                        // session the user moved on from must not linger here.
                        tree.for_each_leaf_mut(&mut |leaf| {
                            if leaf
                                .agent
                                .as_ref()
                                .is_some_and(|agent| !agent.restore_on_startup)
                            {
                                return;
                            }
                            leaf.agent = index.agent_for_surface(
                                workspace_id,
                                pane.pane_id,
                                &tab.id,
                                leaf.leaf_id.as_deref(),
                            );
                        });
                        if let Some(active_leaf) = tree.active_leaf(active_leaf_id.as_deref()) {
                            *agent = active_leaf.agent.clone();
                        }
                    } else {
                        if agent
                            .as_ref()
                            .is_some_and(|agent| !agent.restore_on_startup)
                        {
                            continue;
                        }
                        *agent = index.agent_for_surface(workspace_id, pane.pane_id, &tab.id, None);
                    }
                }
            }
        }
        LayoutNodeState::Split(split) => {
            attach_restorable_agents_to_layout(&mut split.start, workspace_id, index);
            attach_restorable_agents_to_layout(&mut split.end, workspace_id, index);
        }
    }
}

fn agent_hook_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GHOSTDECK_AGENT_HOOK_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = dirs::state_dir() {
        return dir.join(PERSISTENCE_DIR_NAME);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".local/state")
        .join(PERSISTENCE_DIR_NAME)
}

fn temp_session_path(path: &Path) -> PathBuf {
    let temp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(SESSION_FILE_NAME),
        std::process::id()
    );
    path.with_file_name(temp_name)
}

fn default_session_version() -> u32 {
    SESSION_VERSION
}

fn default_sidebar_visible() -> bool {
    true
}

fn default_top_bar_visible() -> bool {
    true
}

fn default_sidebar_width() -> i32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_split_ratio() -> f64 {
    DEFAULT_SPLIT_RATIO
}

fn default_tab_id(prefix: &str) -> String {
    format!("{prefix}-0")
}

fn default_terminal_leaf_id() -> String {
    "leaf-0".to_string()
}

fn build_resume_command(
    kind: RestorableAgentKind,
    session_id: &str,
    launch: Option<&AgentLaunchCommandState>,
) -> Option<String> {
    let session_id = normalized_str(session_id)?;
    let fallback = kind.fallback_executable().to_string();
    let args = launch
        .map(|launch| launch.arguments.clone())
        .filter(|args| !args.is_empty())
        .unwrap_or_else(|| vec![fallback.clone()]);
    let sanitized = sanitize_launch_arguments(kind, &args);
    let executable = launch
        .and_then(|launch| normalized_str(&launch.executable))
        .or_else(|| sanitized.first().cloned())
        .unwrap_or(fallback);
    let preserved_tail = sanitized
        .get(1..)
        .map(|tail| tail.to_vec())
        .unwrap_or_default();

    let mut parts = vec![executable];
    match kind {
        RestorableAgentKind::Codex => {
            parts.push("resume".to_string());
            parts.extend(preserved_tail);
            parts.push(session_id.clone());
        }
        RestorableAgentKind::OpenCode => {
            parts.push("--session".to_string());
            parts.push(session_id.clone());
            parts.extend(preserved_tail);
        }
        RestorableAgentKind::Antigravity => {
            parts.push("--conversation".to_string());
            parts.push(session_id.clone());
            parts.extend(preserved_tail);
        }
        RestorableAgentKind::Claude | RestorableAgentKind::Gemini => {
            parts.push("--resume".to_string());
            parts.push(session_id.clone());
            parts.extend(preserved_tail);
        }
    }

    Some(
        parts
            .iter()
            .map(|part| shell_word(part))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn ghostdeck_cli_executable() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            ghostdeck_cli_candidates(&path)
                .into_iter()
                .find(|candidate| candidate.exists())
        })
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "ghostdeck".to_string())
}

fn ghostdeck_cli_candidates(exe: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    if let Some(dir) = exe.parent() {
        candidates.push(dir.join("ghostdeck-cli"));

        if let Some(libexec_dir) = dir.parent() {
            if let Some(prefix) = libexec_dir.parent() {
                candidates.push(prefix.join("bin/ghostdeck"));
            }
        }
    }

    candidates.push(PathBuf::from("ghostdeck"));
    candidates
}

fn sanitize_launch_arguments(kind: RestorableAgentKind, arguments: &[String]) -> Vec<String> {
    if arguments.is_empty() {
        return vec![kind.fallback_executable().to_string()];
    }
    let mut result = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        if index == 0 {
            result.push(arg.clone());
            index += 1;
            continue;
        }
        if is_resume_selector(kind, arg) || option_takes_secret_value(arg) {
            index += 1;
            if index < arguments.len() && !arguments[index].starts_with('-') {
                index += 1;
            }
            continue;
        }
        if option_is_secret_assignment(arg) {
            index += 1;
            continue;
        }
        if option_takes_safe_value(arg) {
            result.push(arg.clone());
            if index + 1 < arguments.len() {
                result.push(arguments[index + 1].clone());
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if option_is_safe_flag_or_assignment(arg) {
            result.push(arg.clone());
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        break;
    }
    result
}

fn is_resume_selector(kind: RestorableAgentKind, arg: &str) -> bool {
    match kind {
        RestorableAgentKind::Codex => {
            arg == "resume" || arg == "--resume" || arg.starts_with("--resume=")
        }
        RestorableAgentKind::OpenCode => arg == "--session" || arg.starts_with("--session="),
        RestorableAgentKind::Claude | RestorableAgentKind::Gemini => {
            arg == "--resume" || arg.starts_with("--resume=") || arg == "--continue"
        }
        RestorableAgentKind::Antigravity => {
            matches!(
                arg,
                "-r" | "--resume" | "--conversation" | "-c" | "--continue"
            ) || arg.starts_with("--resume=")
                || arg.starts_with("--conversation=")
        }
    }
}

fn option_takes_secret_value(arg: &str) -> bool {
    matches!(
        arg,
        "--api-key" | "--apikey" | "--token" | "--auth-token" | "--password"
    )
}

fn option_is_secret_assignment(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    lower.starts_with("--api-key=")
        || lower.starts_with("--apikey=")
        || lower.starts_with("--token=")
        || lower.starts_with("--auth-token=")
        || lower.starts_with("--password=")
}

fn option_takes_safe_value(arg: &str) -> bool {
    matches!(
        arg,
        "--model"
            | "-m"
            | "--config"
            | "-c"
            | "--profile"
            | "--sandbox"
            | "--approval-policy"
            | "--cwd"
            | "--cd"
            | "--working-directory"
    )
}

fn option_is_safe_flag_or_assignment(arg: &str) -> bool {
    if matches!(
        arg,
        "--dangerously-bypass-approvals-and-sandbox" | "--dangerously-skip-permissions"
    ) {
        return true;
    }
    let Some((name, _)) = arg.split_once('=') else {
        return false;
    };
    option_takes_safe_value(name)
}

fn normalized_str(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Quote only when needed, so the typed command also parses in shells with
/// different quoting rules (fish, nushell).
fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::tempdir;

    static ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        old: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let old = std::env::var_os(key);
            match value {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[test]
    fn persistence_dir_uses_xdg_data_home_directly() {
        let _lock = ENV_TEST_LOCK.lock().expect("env test lock");
        let _xdg = EnvGuard::set("XDG_DATA_HOME", Some("/tmp/ghostdeck-xdg-data"));
        let _home = EnvGuard::set("HOME", Some("/tmp/ghostdeck-home"));

        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/ghostdeck-xdg-data").join(PERSISTENCE_DIR_NAME)
        );
    }

    #[test]
    fn persistence_dir_falls_back_to_home_local_share_when_data_dir_missing() {
        let _lock = ENV_TEST_LOCK.lock().expect("env test lock");
        let _xdg = EnvGuard::set("XDG_DATA_HOME", None);
        let _home = EnvGuard::set("HOME", Some("/tmp/ghostdeck-home"));

        assert_eq!(
            persistence_dir(),
            PathBuf::from("/tmp/ghostdeck-home/.local/share").join(PERSISTENCE_DIR_NAME)
        );
    }

    #[test]
    fn ghostdeck_cli_candidates_cover_installed_and_dev_layouts() {
        let installed = Path::new("/usr/libexec/ghostdeck/ghostdeck-host");
        let candidates = ghostdeck_cli_candidates(installed);
        assert!(candidates.contains(&PathBuf::from("/usr/bin/ghostdeck")));

        let dev = Path::new("/repo/target/debug/ghostdeck");
        let candidates = ghostdeck_cli_candidates(dev);
        assert!(candidates.contains(&PathBuf::from("/repo/target/debug/ghostdeck-cli")));
        assert!(candidates.contains(&PathBuf::from("ghostdeck")));
    }

    #[test]
    fn load_prefers_canonical_session_over_legacy() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        let legacy_path = legacy_workspaces_path_in(dir.path());

        let canonical = AppSessionState {
            workspaces: vec![WorkspaceState {
                id: Some("11111111-1111-4111-8111-111111111111".to_string()),
                name: "canonical".to_string(),
                favorite: true,
                cwd: Some("/canonical".to_string()),
                folder_path: Some("/canonical".to_string()),
                layout: LayoutNodeState::Pane(PaneState::fallback(Some("/canonical"))),
            }],
            ..AppSessionState::default()
        };
        fs::write(
            &canonical_path,
            serde_json::to_string_pretty(&canonical).expect("canonical json"),
        )
        .expect("write canonical");
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&vec![LegacySavedWorkspace {
                name: "legacy".to_string(),
                favorite: false,
                cwd: Some("/legacy".to_string()),
                folder_path: None,
            }])
            .expect("legacy json"),
        )
        .expect("write legacy");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Canonical);
        assert_eq!(loaded.state.workspaces[0].name, "canonical");
    }

    #[test]
    fn old_outer_splits_load_as_tabs_and_save_in_the_new_layout() {
        let dir = tempdir().expect("tempdir");
        let old = AppSessionState {
            workspaces: vec![WorkspaceState {
                id: Some("11111111-1111-4111-8111-111111111111".to_string()),
                name: "old layout".to_string(),
                favorite: false,
                cwd: Some("/tmp".to_string()),
                folder_path: None,
                layout: LayoutNodeState::Split(SplitState {
                    orientation: SplitOrientation::Horizontal,
                    ratio: 0.4,
                    start: Box::new(LayoutNodeState::Pane(PaneState {
                        pane_id: Some(10),
                        active_tab_id: Some("first".to_string()),
                        tabs: vec![TabState::terminal("first", Some("/tmp/first"))],
                    })),
                    end: Box::new(LayoutNodeState::Pane(PaneState {
                        pane_id: Some(11),
                        active_tab_id: Some("browser".to_string()),
                        tabs: vec![
                            TabState {
                                id: "browser".to_string(),
                                custom_name: None,
                                title: None,
                                started_at: None,
                                last_activity_at: None,
                                unread: false,
                                content: TabContentState::Browser {
                                    uri: Some("https://example.com".to_string()),
                                },
                            },
                            TabState::terminal("second", Some("/tmp/second")),
                        ],
                    })),
                }),
            }],
            ..AppSessionState::default()
        };
        fs::write(
            canonical_session_path_in(dir.path()),
            serde_json::to_vec(&old).unwrap(),
        )
        .expect("write old session");

        let mut loaded = load_session_from_dir(dir.path()).state;
        let LayoutNodeState::Pane(pane) = &loaded.workspaces[0].layout else {
            panic!("outer splits must be flattened");
        };
        assert_eq!(pane.pane_id, Some(10));
        assert_eq!(pane.active_tab_id.as_deref(), Some("first"));
        assert_eq!(
            pane.tabs
                .iter()
                .map(|tab| tab.id.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second"]
        );

        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{"sessions":{"agent":{"session_id":"agent","workspace_id":"11111111-1111-4111-8111-111111111111","surface_id":"11:second:leaf-0","updated_at":1.0}}}"#,
        )
        .expect("write old agent record");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        attach_restorable_agents_to_layout(
            &mut loaded.workspaces[0].layout,
            "11111111-1111-4111-8111-111111111111",
            &index,
        );
        let LayoutNodeState::Pane(pane) = &loaded.workspaces[0].layout else {
            unreachable!()
        };
        let TabContentState::Terminal { agent, .. } = &pane.tabs[1].content else {
            unreachable!()
        };
        assert_eq!(
            agent.as_ref().map(|agent| agent.session_id.as_str()),
            Some("agent")
        );

        save_session_atomic_in(dir.path(), &loaded).expect("save migrated session");
        assert_eq!(load_session_from_dir(dir.path()).state, loaded);
    }

    #[test]
    fn load_migrates_legacy_workspaces_when_canonical_missing() {
        let dir = tempdir().expect("tempdir");
        let legacy_path = legacy_workspaces_path_in(dir.path());
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&vec![LegacySavedWorkspace {
                name: "legacy".to_string(),
                favorite: true,
                cwd: Some("/tmp/project".to_string()),
                folder_path: None,
            }])
            .expect("legacy json"),
        )
        .expect("write legacy");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Legacy);
        assert_eq!(loaded.state.workspaces.len(), 1);
        assert_eq!(loaded.state.workspaces[0].name, "legacy");
        let LayoutNodeState::Pane(pane) = &loaded.state.workspaces[0].layout else {
            panic!("legacy migration should create a pane layout");
        };
        assert_eq!(pane.tabs.len(), 1);
        match &pane.tabs[0].content {
            TabContentState::Terminal { cwd, .. } => {
                assert_eq!(cwd.as_deref(), Some("/tmp/project"));
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn load_returns_empty_state_for_corrupt_canonical_file() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        fs::write(&canonical_path, "{not-json").expect("write corrupt canonical");

        let loaded = load_session_from_dir(dir.path());
        assert_eq!(loaded.source, SessionLoadSource::Canonical);
        assert_eq!(loaded.state, AppSessionState::default());
    }

    #[test]
    fn load_defaults_top_bar_visible_when_omitted_from_session_json() {
        let dir = tempdir().expect("tempdir");
        let canonical_path = canonical_session_path_in(dir.path());
        fs::write(
            &canonical_path,
            r#"{
                "version": 1,
                "active_workspace_index": 0,
                "sidebar": {
                    "visible": true,
                    "width": 220
                },
                "workspaces": []
            }"#,
        )
        .expect("write canonical");

        let loaded = load_session_from_dir(dir.path());
        assert!(loaded.state.top_bar_visible);
    }

    #[test]
    fn save_session_atomic_writes_canonical_file() {
        let dir = tempdir().expect("tempdir");
        let mut pane = PaneState::fallback(Some("/tmp"));
        pane.tabs[0].started_at = Some(1_699_999_000);
        pane.tabs[0].last_activity_at = Some(1_700_000_000);
        let state = AppSessionState {
            window: WindowState {
                width: 1280,
                height: 720,
                maximized: true,
                fullscreened: false,
            },
            workspaces: vec![WorkspaceState {
                id: Some("22222222-2222-4222-8222-222222222222".to_string()),
                name: "workspace".to_string(),
                favorite: false,
                cwd: Some("/tmp".to_string()),
                folder_path: Some("/tmp".to_string()),
                layout: LayoutNodeState::Pane(pane),
            }],
            ..AppSessionState::default()
        };

        let path = save_session_atomic_in(dir.path(), &state).expect("save canonical session");
        assert_eq!(path, canonical_session_path_in(dir.path()));
        let raw = fs::read_to_string(path).expect("read canonical session");
        let decoded: AppSessionState =
            serde_json::from_str(&raw).expect("decode canonical session");
        assert_eq!(decoded.version, SESSION_VERSION);
        assert_eq!(
            decoded.workspaces[0].id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(decoded.workspaces[0].name, "workspace");
        assert_eq!(decoded.window, state.window);
        let LayoutNodeState::Pane(pane) = &decoded.workspaces[0].layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.tabs[0].started_at, Some(1_699_999_000));
        assert_eq!(pane.tabs[0].last_activity_at, Some(1_700_000_000));
    }

    #[test]
    fn workspace_id_defaults_for_legacy_session_json() {
        let raw = r#"{
            "version": 1,
            "workspaces": [{
                "name": "legacy-shape",
                "favorite": false,
                "layout": {
                    "kind": "pane",
                    "active_tab_id": "terminal-0",
                    "tabs": [{
                        "id": "terminal-0",
                        "tab_kind": "terminal",
                        "cwd": "/tmp/project"
                    }]
                }
            }]
        }"#;

        let decoded: AppSessionState = serde_json::from_str(raw).expect("decode legacy shape");
        assert_eq!(decoded.workspaces[0].id, None);
        assert_eq!(decoded.window, WindowState::default());
        let LayoutNodeState::Pane(pane) = &decoded.workspaces[0].layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.tabs[0].started_at, None);
    }

    #[test]
    fn hook_index_attaches_agent_to_matching_workspace_surface() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(42),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState::terminal("tab-a", Some("/tmp/project"))],
        });

        attach_restorable_agents_to_layout(&mut layout, "workspace-a", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                let agent = agent.as_ref().expect("agent metadata");
                assert_eq!(agent.kind, RestorableAgentKind::Codex);
                assert_eq!(agent.session_id, "session-a");
                assert_eq!(
                    agent.resume_command(),
                    Some((
                        "cd /tmp/project && codex resume session-a".to_string(),
                        Some("/tmp/project".to_string())
                    ))
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn hook_index_falls_back_to_surface_when_workspace_id_drifted() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        let agent = index
            .agent_for_surface("new-workspace", Some(42), "tab-a", None)
            .expect("agent by surface fallback");
        assert_eq!(agent.kind, RestorableAgentKind::Codex);
        assert_eq!(agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_does_not_fall_back_to_ambiguous_surface() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "29:terminal-0",
                        "cwd": "/tmp/project-a",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-a",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    },
                    "session-b": {
                        "session_id": "session-b",
                        "workspace_id": "workspace-b",
                        "surface_id": "29:terminal-0",
                        "cwd": "/tmp/project-b",
                        "pid": 2,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-b",
                            "environment": {},
                            "captured_at": 11.0
                        },
                        "updated_at": 11.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        assert!(
            index
                .agent_for_surface("workspace-c", Some(29), "terminal-0", None)
                .is_none(),
            "duplicate surfaces across workspaces must not pick an unrelated latest session"
        );
        let exact_agent = index
            .agent_for_surface("workspace-a", Some(29), "terminal-0", None)
            .expect("exact workspace/surface match");
        assert_eq!(exact_agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_falls_back_to_tab_id_when_pane_id_is_missing() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        let agent = index
            .agent_for_surface("new-workspace", None, "tab-a", None)
            .expect("agent by tab id fallback");
        assert_eq!(agent.kind, RestorableAgentKind::Codex);
        assert_eq!(agent.session_id, "session-a");
    }

    #[test]
    fn hook_index_does_not_fall_back_to_ambiguous_tab_id() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "42:terminal-0",
                        "cwd": "/tmp/project-a",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-a",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    },
                    "session-b": {
                        "session_id": "session-b",
                        "workspace_id": "workspace-b",
                        "surface_id": "99:terminal-0",
                        "cwd": "/tmp/project-b",
                        "pid": 2,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-b",
                            "environment": {},
                            "captured_at": 11.0
                        },
                        "updated_at": 11.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());

        assert!(
            index
                .agent_for_surface("workspace-c", None, "terminal-0", None)
                .is_none(),
            "duplicate tab ids must not pick an unrelated latest session"
        );
        let exact_agent = index
            .agent_for_surface("workspace-a", Some(42), "terminal-0", None)
            .expect("exact surface match");
        assert_eq!(exact_agent.session_id, "session-a");
    }

    #[test]
    fn hook_merge_drops_persisted_agent_when_index_misses() {
        let index = RestorableAgentIndex::default();
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(42),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState {
                id: "tab-a".to_string(),
                custom_name: None,
                title: None,
                started_at: None,
                last_activity_at: None,
                unread: false,
                content: TabContentState::Terminal {
                    cwd: Some("/tmp/project".to_string()),
                    agent: Some(RestorableAgentState {
                        kind: RestorableAgentKind::Codex,
                        session_id: "persisted-session".to_string(),
                        cwd: Some("/tmp/project".to_string()),
                        launch_command: None,
                        restore_on_startup: true,
                    }),
                    tree: Some(Box::new(TerminalTreeState::single_leaf(
                        Some("/tmp/project"),
                        Some(RestorableAgentState {
                            kind: RestorableAgentKind::Codex,
                            session_id: "persisted-session".to_string(),
                            cwd: Some("/tmp/project".to_string()),
                            launch_command: None,
                            restore_on_startup: true,
                        }),
                    ))),
                    active_leaf_id: Some(default_terminal_leaf_id()),
                },
            }],
        });

        attach_restorable_agents_to_layout(&mut layout, "workspace-a", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                // The hook store forgot the session (the user moved on).
                assert_eq!(agent, &None);
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn hook_merge_recovers_agent_without_workspace_or_pane_id() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "old-workspace",
                        "surface_id": "42:tab-a",
                        "cwd": "/tmp/project",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState::terminal("tab-a", Some("/tmp/project"))],
        });

        attach_restorable_agents_to_layout(&mut layout, "", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal { agent, .. } => {
                assert_eq!(
                    agent.as_ref().map(|agent| agent.session_id.as_str()),
                    Some("session-a")
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn terminal_tab_state_round_trips_restorable_agent_metadata() {
        let tab = TabState {
            id: "tab-a".to_string(),
            custom_name: None,
            title: None,
            started_at: None,
            last_activity_at: None,
            unread: false,
            content: TabContentState::Terminal {
                cwd: Some("/tmp/project".to_string()),
                agent: Some(RestorableAgentState {
                    kind: RestorableAgentKind::Codex,
                    session_id: "sess-123".to_string(),
                    cwd: Some("/tmp/project".to_string()),
                    launch_command: Some(AgentLaunchCommandState {
                        executable: "codex".to_string(),
                        arguments: vec![
                            "codex".to_string(),
                            "--model".to_string(),
                            "gpt-5.5".to_string(),
                        ],
                        cwd: Some("/tmp/project".to_string()),
                        environment: Default::default(),
                        captured_at: Some(12.0),
                    }),
                    restore_on_startup: true,
                }),
                tree: Some(Box::new(TerminalTreeState::single_leaf(
                    Some("/tmp/project"),
                    Some(RestorableAgentState {
                        kind: RestorableAgentKind::Codex,
                        session_id: "sess-123".to_string(),
                        cwd: Some("/tmp/project".to_string()),
                        launch_command: Some(AgentLaunchCommandState {
                            executable: "codex".to_string(),
                            arguments: vec![
                                "codex".to_string(),
                                "--model".to_string(),
                                "gpt-5.5".to_string(),
                            ],
                            cwd: Some("/tmp/project".to_string()),
                            environment: Default::default(),
                            captured_at: Some(12.0),
                        }),
                        restore_on_startup: true,
                    }),
                ))),
                active_leaf_id: Some(default_terminal_leaf_id()),
            },
        };

        let raw = serde_json::to_string(&tab).expect("encode tab");
        let decoded: TabState = serde_json::from_str(&raw).expect("decode tab");

        match decoded.content {
            TabContentState::Terminal { agent, .. } => {
                let agent = agent.expect("agent metadata");
                assert_eq!(agent.kind, RestorableAgentKind::Codex);
                assert_eq!(agent.session_id, "sess-123");
                assert_eq!(
                    agent
                        .launch_command
                        .expect("launch command")
                        .arguments
                        .as_slice(),
                    ["codex", "--model", "gpt-5.5"]
                );
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn normalize_layout_migrates_legacy_terminal_tab_to_tree() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(7),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState {
                id: "tab-a".to_string(),
                custom_name: None,
                title: None,
                started_at: None,
                last_activity_at: None,
                unread: false,
                content: TabContentState::Terminal {
                    cwd: Some("/tmp/project".to_string()),
                    agent: None,
                    tree: None,
                    active_leaf_id: None,
                },
            }],
        });

        normalize_layout(&mut layout, None);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        match &pane.tabs[0].content {
            TabContentState::Terminal {
                tree,
                active_leaf_id,
                ..
            } => {
                assert_eq!(active_leaf_id.as_deref(), Some("leaf-0"));
                let Some(tree) = tree else {
                    panic!("expected single-leaf tree");
                };
                let TerminalTreeState::Leaf(leaf) = tree.as_ref() else {
                    panic!("expected single-leaf tree");
                };
                assert_eq!(leaf.leaf_id.as_deref(), Some("leaf-0"));
                assert_eq!(leaf.cwd.as_deref(), Some("/tmp/project"));
            }
            other => panic!("expected terminal tab, got {other:?}"),
        }
    }

    #[test]
    fn normalize_layout_dedupes_duplicate_tab_ids() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(7),
            active_tab_id: Some("terminal-0".to_string()),
            tabs: vec![
                TabState::terminal("terminal-0", Some("/tmp/project-a")),
                TabState::terminal("terminal-0", Some("/tmp/project-b")),
            ],
        });

        normalize_layout(&mut layout, None);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.active_tab_id.as_deref(), Some("terminal-0"));
        assert_eq!(
            pane.tabs
                .iter()
                .map(|tab| tab.id.as_str())
                .collect::<Vec<_>>(),
            vec!["terminal-0", "terminal-1"]
        );
    }

    #[test]
    fn normalize_layout_dedupes_duplicate_terminal_leaf_ids() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(7),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState {
                id: "tab-a".to_string(),
                custom_name: None,
                title: None,
                started_at: None,
                last_activity_at: None,
                unread: false,
                content: TabContentState::Terminal {
                    cwd: Some("/tmp/project-a".to_string()),
                    agent: None,
                    tree: Some(Box::new(TerminalTreeState::Split(TerminalSplitState {
                        orientation: SplitOrientation::Horizontal,
                        ratio: 0.5,
                        start: Box::new(TerminalTreeState::Leaf(Box::new(TerminalLeafState {
                            leaf_id: None,
                            creator_surface_id: None,
                            cwd: Some("/tmp/project-a".to_string()),
                            agent: None,
                        }))),
                        end: Box::new(TerminalTreeState::Leaf(Box::new(TerminalLeafState {
                            leaf_id: Some("leaf-0".to_string()),
                            creator_surface_id: None,
                            cwd: Some("/tmp/project-b".to_string()),
                            agent: None,
                        }))),
                    }))),
                    active_leaf_id: Some("leaf-0".to_string()),
                },
            }],
        });

        normalize_layout(&mut layout, None);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        let TabContentState::Terminal {
            tree,
            active_leaf_id,
            cwd,
            ..
        } = &pane.tabs[0].content
        else {
            panic!("expected terminal tab");
        };
        let Some(tree) = tree else {
            panic!("expected split tree");
        };
        let TerminalTreeState::Split(tree) = tree.as_ref() else {
            panic!("expected split tree");
        };
        let TerminalTreeState::Leaf(start) = tree.start.as_ref() else {
            panic!("expected first leaf");
        };
        let TerminalTreeState::Leaf(end) = tree.end.as_ref() else {
            panic!("expected second leaf");
        };
        assert_eq!(start.leaf_id.as_deref(), Some("leaf-0"));
        assert_eq!(end.leaf_id.as_deref(), Some("leaf-1"));
        assert_eq!(active_leaf_id.as_deref(), Some("leaf-0"));
        assert_eq!(cwd.as_deref(), Some("/tmp/project-a"));
    }

    #[test]
    fn hook_index_attaches_agent_to_matching_leaf_surface() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("codex-hook-sessions.json"),
            r#"{
                "version": 1,
                "sessions": {
                    "session-a": {
                        "session_id": "session-a",
                        "workspace_id": "workspace-a",
                        "surface_id": "42:tab-a:leaf-b",
                        "cwd": "/tmp/project-b",
                        "pid": 1,
                        "launch_command": {
                            "executable": "codex",
                            "arguments": ["codex"],
                            "cwd": "/tmp/project-b",
                            "environment": {},
                            "captured_at": 10.0
                        },
                        "updated_at": 10.0
                    }
                }
            }"#,
        )
        .expect("write hook state");
        let index = RestorableAgentIndex::load_from_dir(dir.path());
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: Some(42),
            active_tab_id: Some("tab-a".to_string()),
            tabs: vec![TabState {
                id: "tab-a".to_string(),
                custom_name: None,
                title: None,
                started_at: None,
                last_activity_at: None,
                unread: false,
                content: TabContentState::Terminal {
                    cwd: Some("/tmp/project-a".to_string()),
                    agent: None,
                    tree: Some(Box::new(TerminalTreeState::Split(TerminalSplitState {
                        orientation: SplitOrientation::Horizontal,
                        ratio: 0.5,
                        start: Box::new(TerminalTreeState::Leaf(Box::new(TerminalLeafState {
                            leaf_id: Some("leaf-a".to_string()),
                            creator_surface_id: None,
                            cwd: Some("/tmp/project-a".to_string()),
                            agent: None,
                        }))),
                        end: Box::new(TerminalTreeState::Leaf(Box::new(TerminalLeafState {
                            leaf_id: Some("leaf-b".to_string()),
                            creator_surface_id: None,
                            cwd: Some("/tmp/project-b".to_string()),
                            agent: None,
                        }))),
                    }))),
                    active_leaf_id: Some("leaf-b".to_string()),
                },
            }],
        });

        attach_restorable_agents_to_layout(&mut layout, "workspace-a", &index);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        let TabContentState::Terminal { tree, agent, .. } = &pane.tabs[0].content else {
            panic!("expected terminal tab");
        };
        let Some(tree) = tree else {
            panic!("expected split tree");
        };
        let TerminalTreeState::Split(tree) = tree.as_ref() else {
            panic!("expected split tree");
        };
        let TerminalTreeState::Leaf(leaf) = tree.end.as_ref() else {
            panic!("expected second leaf");
        };
        assert_eq!(
            leaf.agent.as_ref().map(|agent| agent.session_id.as_str()),
            Some("session-a")
        );
        // The other split has no record of its own and must not resume it too.
        let TerminalTreeState::Leaf(other) = tree.start.as_ref() else {
            panic!("expected first leaf");
        };
        assert_eq!(other.agent, None);
        assert_eq!(
            agent.as_ref().map(|agent| agent.session_id.as_str()),
            Some("session-a")
        );
    }

    #[test]
    fn restorable_agent_resume_command_quotes_only_when_needed() {
        let agent = RestorableAgentState {
            kind: RestorableAgentKind::Codex,
            session_id: "sess-123".to_string(),
            cwd: Some("/tmp/project".to_string()),
            launch_command: Some(AgentLaunchCommandState {
                executable: "codex".to_string(),
                arguments: vec![
                    "codex".to_string(),
                    "--profile".to_string(),
                    "it's here".to_string(),
                ],
                cwd: Some("/tmp/project".to_string()),
                environment: Default::default(),
                captured_at: Some(12.0),
            }),
            restore_on_startup: true,
        };

        assert_eq!(
            agent.resume_command(),
            Some((
                "cd /tmp/project && codex resume --profile 'it'\\''s here' sess-123".to_string(),
                Some("/tmp/project".to_string())
            ))
        );
    }

    #[test]
    fn legacy_restorable_agent_without_restore_marker_does_not_resume() {
        let agent = RestorableAgentState {
            kind: RestorableAgentKind::Codex,
            session_id: "old-stale-session".to_string(),
            cwd: Some("/tmp/project".to_string()),
            launch_command: None,
            restore_on_startup: false,
        };

        assert_eq!(agent.resume_command(), None);
    }

    #[test]
    fn normalize_layout_falls_back_to_first_tab_when_active_tab_is_stale() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: Some("missing".to_string()),
            tabs: vec![TabState {
                id: "keybinds-1".to_string(),
                custom_name: None,
                title: None,
                started_at: None,
                last_activity_at: None,
                unread: false,
                content: TabContentState::Keybinds {},
            }],
        });

        normalize_layout(&mut layout, None);

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.active_tab_id.as_deref(), Some("keybinds-1"));
    }

    #[test]
    fn normalize_layout_rebuilds_empty_pane_from_working_directory() {
        let mut layout = LayoutNodeState::Pane(PaneState {
            pane_id: None,
            active_tab_id: None,
            tabs: Vec::new(),
        });

        normalize_layout(&mut layout, Some("/tmp/project"));

        let LayoutNodeState::Pane(pane) = layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.tabs.len(), 1);
        match &pane.tabs[0].content {
            TabContentState::Terminal { cwd, .. } => {
                assert_eq!(cwd.as_deref(), Some("/tmp/project"));
            }
            other => panic!("expected terminal fallback, got {other:?}"),
        }
    }

    #[test]
    fn keybind_tab_round_trips_through_session_json() {
        let state = AppSessionState {
            top_bar_visible: false,
            workspaces: vec![WorkspaceState {
                id: Some("33333333-3333-4333-8333-333333333333".to_string()),
                name: "workspace".to_string(),
                favorite: false,
                cwd: None,
                folder_path: None,
                layout: LayoutNodeState::Pane(PaneState {
                    pane_id: None,
                    active_tab_id: Some("keybinds-1".to_string()),
                    tabs: vec![TabState {
                        id: "keybinds-1".to_string(),
                        custom_name: None,
                        title: None,
                        started_at: None,
                        last_activity_at: None,
                        unread: true,
                        content: TabContentState::Keybinds {},
                    }],
                }),
            }],
            ..AppSessionState::default()
        };

        let raw = serde_json::to_string(&state).expect("serialize session");
        let decoded: AppSessionState = serde_json::from_str(&raw).expect("deserialize session");

        assert!(!decoded.top_bar_visible);
        let LayoutNodeState::Pane(pane) = &decoded.workspaces[0].layout else {
            panic!("expected pane");
        };
        assert_eq!(pane.active_tab_id.as_deref(), Some("keybinds-1"));
        assert!(pane.tabs[0].unread);
        assert!(matches!(pane.tabs[0].content, TabContentState::Keybinds {}));
    }

    #[test]
    fn split_ratio_helpers_clamp_invalid_values() {
        assert_eq!(clamp_split_ratio(f64::NAN), DEFAULT_SPLIT_RATIO);
        assert_eq!(split_ratio_from_position(0, 0), DEFAULT_SPLIT_RATIO);
        assert!(split_ratio_from_position(9999, 10) <= MAX_SPLIT_RATIO);
        assert_eq!(split_position_from_ratio(f64::INFINITY, 200), 100);
    }

    #[test]
    fn snapshot_split_ratio_preserves_stored_ratio_when_unallocated() {
        assert_eq!(snapshot_split_ratio(0, 0, Some(0.73)), 0.73);
        assert_eq!(
            snapshot_split_ratio(0, 0, Some(f64::INFINITY)),
            DEFAULT_SPLIT_RATIO
        );
        assert_eq!(snapshot_split_ratio(0, 0, None), DEFAULT_SPLIT_RATIO);
    }

    #[test]
    fn restored_agent_without_pid_is_found_among_its_surface_processes() {
        let surface_id = format!("alive-test-{}", std::process::id());
        let record: HookSessionRecord = serde_json::from_value(serde_json::json!({
            "session_id": "s", "workspace_id": "w", "surface_id": surface_id, "updated_at": 0.0,
        }))
        .expect("record");
        let alive = || record.process_alive(RestorableAgentKind::Antigravity);
        assert_eq!(alive(), Some(false));

        let mut agent = std::process::Command::new("bash")
            .args(["-c", "exec -a agy sleep 30"])
            .env("GHOSTDECK_SURFACE_ID", &surface_id)
            .spawn()
            .expect("spawn");
        let found = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            alive() == Some(true)
        });
        agent.kill().expect("kill");
        agent.wait().expect("wait");
        assert!(found);
        assert_eq!(alive(), Some(false));
    }
}
