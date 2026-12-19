mod thread_switcher;
mod thread_tabs;

use acp_thread::ThreadStatus;
use action_log::DiffStats;
use agent::{ThreadStore, ZED_AGENT_ID};
use agent_client_protocol::v2::schema as acp;
use agent_settings::{AgentSettings, THREADS_LIST_MAX_WIDTH, THREADS_LIST_MIN_WIDTH};
use agent_ui::terminal_thread_metadata_store::{
    TerminalThreadMetadata, TerminalThreadMetadataStore, same_terminal_remote_connection,
    terminal_remote_route_is_known, terminal_title_prefix,
};
use agent_ui::thread_metadata_store::{
    ArchiveRestoreGuard, ThreadMetadata, ThreadMetadataStore, ThreadTitleChanged, WorktreePaths,
    worktree_info_from_thread_paths,
};
use agent_ui::threads_archive_view::{
    ThreadsArchiveView, ThreadsArchiveViewEvent, format_history_entry_timestamp,
    fuzzy_match_positions,
};
use agent_ui::{
    AcpThreadImportOnboarding, Agent, AgentPanel, AgentPanelEvent, AgentThreadSource,
    ArchiveSelectedThread, CrossChannelImportOnboarding, DEFAULT_THREAD_TITLE, NewTerminalThread,
    NewThread, RenameSelectedThread, TerminalId, ThreadId, ThreadImportModal,
    ThreadTitleRegenerationResult, channels_with_threads, import_threads_from_other_channels,
};
use agent_ui::{MessageEditorEvent, StateChange, thread_worktree_archive};
use anyhow::Context as _;
use chrono::{DateTime, Utc};
use editor::Editor;
use feature_flags::{
    AcpBetaFeatureFlag, AgentThreadWorktreeLabel, AgentThreadWorktreeLabelFlag, FeatureFlag,
    FeatureFlagAppExt as _,
};
use gpui::{
    Action as _, AnyElement, AnyView, App, ClickEvent, Context, Decorations, DismissEvent, Entity,
    EntityId, FocusHandle, Focusable, KeyContext, ListState, Modifiers, Pixels, Render,
    SharedString, Task, TaskExt, WeakEntity, Window, WindowBackgroundAppearance, WindowHandle,
    linear_color_stop, linear_gradient, list, prelude::*, px,
};
use itertools::Itertools;
use language_model::LanguageModelRegistry;
use menu::{
    Cancel, Confirm, SelectChild, SelectFirst, SelectLast, SelectNext, SelectParent, SelectPrevious,
};
use notifications::status_toast::StatusToast;
use platform_title_bar::{
    SidebarWindowControls, TitleBarSettings, apply_title_bar_insets, sidebar_header_height,
    traffic_light_drag_area,
};
use project::project_settings::ProjectSettings;
use project::{AgentId, AgentRegistryStore, Event as ProjectEvent};
#[cfg(test)]
use project::{WorktreeId, git_store::WorktreeRemovalUncertain};
use recent_projects::sidebar_recent_projects::SidebarRecentProjects;
use remote::RemoteConnectionOptions;

use serde::{Deserialize, Serialize};
use settings::{Settings as _, SettingsStore};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use theme::{ActiveTheme, CLIENT_SIDE_DECORATION_ROUNDING};
use ui::{
    AgentThreadStatus, CommonAnimationExt, ContextMenu, ContextMenuEntry, Divider, GradientFade,
    HighlightedLabel, KeyBinding, PopoverMenu, PopoverMenuHandle, ProjectEmptyState, ScrollAxes,
    Scrollbars, Tab, ThreadItem, ThreadItemWorktreeInfo, TintColor, Tooltip, WithScrollbar,
    prelude::*, render_modifiers, right_click_menu,
};
use unicode_segmentation::UnicodeSegmentation as _;
use util::ResultExt as _;
use util::path_list::PathList;
use util::paths::PathExt as _;
use workspace::notifications::NotifyTaskExt as _;
use workspace::{
    CloseWindow, FocusWorkspaceSidebar, MoveProjectDown, MoveProjectUp, MultiWorkspace,
    MultiWorkspaceEvent, NextProject, NextThread, Open, OpenMode, PreviousProject, PreviousThread,
    ProjectGroupKey, RemovalIntent, Sidebar as WorkspaceSidebar, SidebarSide, Toast,
    ToggleWorkspaceSidebar, Workspace, notifications::NotificationId, sidebar_side_context_menu,
};

use git_ui_core::worktree_labels::workspace_menu_worktree_labels;
use git_ui_core::worktree_picker::WorktreePicker;
use git_ui_core::worktree_service::{RemoteBranchName, worktree_create_targets};
use zed_actions::editor::{MoveDown, MoveUp};
use zed_actions::{CreateWorktree, NewWorktreeBranchTarget, OpenRecent};

use zed_actions::agents_sidebar::{FocusSidebarFilter, ToggleThreadSwitcher};

use crate::thread_switcher::{
    ThreadSwitcher, ThreadSwitcherEntry, ThreadSwitcherEvent, ThreadSwitcherSelection,
    ThreadSwitcherTerminalEntry, ThreadSwitcherThreadEntry,
};
use crate::thread_tabs::ThreadTabsRow;

#[cfg(test)]
mod sidebar_tests;

gpui::actions!(
    agents_sidebar,
    [
        /// Creates a new thread in the currently selected or active project group.
        NewThreadInGroup,
        /// Toggles between the thread list and the thread history.
        ToggleThreadHistory,
    ]
);

gpui::actions!(
    dev,
    [
        /// Dumps multi-workspace state (projects, worktrees, active threads) into a new buffer.
        DumpWorkspaceInfo,
    ]
);

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SerializedSidebarView {
    #[default]
    ThreadList,
    #[serde(alias = "Archive")]
    History,
}

#[derive(Clone, Copy)]
enum NewEntryTarget {
    LastCreatedKind,
    Terminal,
}

#[derive(Default, Serialize, Deserialize)]
struct SerializedSidebar {
    #[serde(default)]
    width: Option<f32>,
    /// Whether `width` came from the user dragging the divider.
    ///
    /// Legacy state recorded every width without this flag. A width other than
    /// the old default of 300 pixels still identifies a manual resize. Only
    /// that ambiguous default falls back to `agent.threads_sidebar.default_width`.
    #[serde(default)]
    width_set_by_user: bool,
    #[serde(default)]
    active_view: SerializedSidebarView,
}

#[derive(Debug, Default)]
enum SidebarView {
    #[default]
    ThreadList,
    Archive(Entity<ThreadsArchiveView>),
}

#[cfg(test)]
enum ArchiveWorktreeOutcome {
    Success,
    Cancelled,
    Skipped { archived: usize },
    Partial { error: Option<anyhow::Error> },
}

#[cfg(test)]
#[derive(Clone)]
struct ArchiveRootOwners {
    thread: Option<ThreadId>,
    terminal: Option<TerminalId>,
    detached_workspaces: Vec<Entity<Workspace>>,
}

#[derive(Clone, Debug, PartialEq)]
enum ActiveEntry {
    Thread {
        thread_id: agent_ui::ThreadId,
        /// Stable remote identifier, used for matching when thread_id
        /// differs (e.g. after cross-window activation creates a new
        /// local ThreadId).
        session_id: Option<acp::SessionId>,
        workspace: Entity<Workspace>,
    },
    Terminal {
        terminal_id: TerminalId,
        workspace: Entity<Workspace>,
    },
}

impl ActiveEntry {
    fn workspace(&self) -> &Entity<Workspace> {
        match self {
            ActiveEntry::Thread { workspace, .. } | ActiveEntry::Terminal { workspace, .. } => {
                workspace
            }
        }
    }

    fn is_active_thread(&self, thread_id: &agent_ui::ThreadId) -> bool {
        matches!(self, ActiveEntry::Thread { thread_id: active_thread_id, .. } if active_thread_id == thread_id)
    }

    fn is_active_terminal(&self, terminal_id: TerminalId) -> bool {
        matches!(self, ActiveEntry::Terminal { terminal_id: active_terminal_id, .. } if *active_terminal_id == terminal_id)
    }

    fn matches_entry(&self, entry: &ListEntry) -> bool {
        match (self, entry) {
            (
                ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    ..
                },
                ListEntry::Thread(thread),
            ) => {
                *thread_id == thread.metadata.thread_id
                    || session_id
                        .as_ref()
                        .zip(thread.metadata.session_id.as_ref())
                        .is_some_and(|(a, b)| a == b)
            }
            (ActiveEntry::Terminal { terminal_id, .. }, ListEntry::Terminal(terminal)) => {
                *terminal_id == terminal.metadata.terminal_id
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveThreadInfo {
    session_id: acp::SessionId,
    title: SharedString,
    status: AgentThreadStatus,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    is_background: bool,
    is_title_generating: bool,
    diff_stats: DiffStats,
}

#[derive(Clone)]
enum ThreadEntryWorkspace {
    Open(Entity<Workspace>),
    Closed {
        /// The paths this entry uses (may point to linked worktrees).
        folder_paths: PathList,
        /// The project group this entry belongs to.
        project_group_key: ProjectGroupKey,
    },
}

impl ThreadEntryWorkspace {
    fn can_access_terminal(&self, metadata: &TerminalThreadMetadata, cx: &App) -> bool {
        if terminal_remote_route_is_known(metadata.remote_connection.as_ref()) {
            return true;
        }
        let Self::Open(workspace) = self else {
            return false;
        };
        let workspace = workspace.read(cx);
        same_terminal_remote_connection(
            workspace.project().read(cx).remote_connection_options(cx),
            metadata.remote_connection.as_ref(),
        ) && workspace.panel::<AgentPanel>(cx).is_some_and(|panel| {
            panel
                .read(cx)
                .has_live_or_pending_terminal(metadata.terminal_id, cx)
        })
    }
}

/// If the title begins with a decorative prefix (such as a leading emoji,
/// spinner glyph, or symbol the agent prefixed the title with), splits that
/// prefix off so a single representative glyph can be displayed in place of the
/// entry's icon.
fn split_leading_icon_char(
    title: &SharedString,
    highlight_positions: &[usize],
) -> Option<(SharedString, SharedString, Vec<usize>)> {
    let prefix = terminal_title_prefix(title)?;
    let icon_char = pick_icon_glyph(prefix)?;

    let stripped_len = prefix.len();
    let trimmed_title = &title[stripped_len..];
    if trimmed_title.is_empty() {
        return None;
    }

    let adjusted_positions = highlight_positions
        .iter()
        .filter(|&&position| position >= stripped_len)
        .map(|&position| position - stripped_len)
        .collect();

    Some((
        icon_char,
        trimmed_title.to_string().into(),
        adjusted_positions,
    ))
}

/// Picks a single glyph to render as the icon from a detected title prefix.
///
/// We only ever show one glyph, so this makes a best effort to choose a
/// meaningful one by glancing at the leading characters of the prefix:
/// runs of `.` are condensed into a single ellipsis, surrounding ASCII brackets
/// are stripped (so `[!]` yields `!`), and a leading run of the same character
/// is collapsed (so `>>>` yields `>`). The result is the first grapheme cluster
/// of whatever remains, keeping multi-codepoint emoji intact.
fn pick_icon_glyph(prefix: &str) -> Option<SharedString> {
    let prefix = prefix.trim();
    if prefix.is_empty() {
        return None;
    }

    // Strip a single pair of surrounding ASCII brackets, e.g. `[!]` -> `!`.
    let unwrapped = match prefix.chars().next() {
        Some('[') => prefix.strip_prefix('[').and_then(|s| s.strip_suffix(']')),
        Some('(') => prefix.strip_prefix('(').and_then(|s| s.strip_suffix(')')),
        Some('{') => prefix.strip_prefix('{').and_then(|s| s.strip_suffix('}')),
        Some('<') => prefix.strip_prefix('<').and_then(|s| s.strip_suffix('>')),
        _ => None,
    };
    let prefix = unwrapped
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(prefix);

    // Condense a leading run of dots (`...`) into a single ellipsis.
    if prefix.starts_with("..") {
        return Some("\u{2026}".into());
    }

    // Take the first grapheme cluster so multi-codepoint emoji stay intact.
    let first_grapheme = prefix.graphemes(true).next()?;
    if first_grapheme.trim().is_empty() {
        return None;
    }

    Some(first_grapheme.to_string().into())
}

fn draft_display_label_for_thread_metadata(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    cx: &App,
) -> Option<(SharedString, DraftKind)> {
    let workspace = match workspace {
        ThreadEntryWorkspace::Open(workspace) => Some(workspace),
        ThreadEntryWorkspace::Closed { .. } => None,
    };

    if let Some(label) =
        agent_ui::draft_prompt_store::display_label_for_draft(workspace, metadata.thread_id, cx)
    {
        return Some((label, DraftKind::WithContent));
    }

    let placeholder = agent_ui::draft_prompt_store::empty_draft_placeholder_label(
        workspace,
        &metadata.agent_id,
        cx,
    );
    Some((placeholder, DraftKind::Empty))
}

fn thread_metadata_would_render_sidebar_row(
    metadata: &ThreadMetadata,
    workspace: &ThreadEntryWorkspace,
    cx: &App,
) -> bool {
    if !metadata.is_draft() {
        return true;
    }

    draft_display_label_for_thread_metadata(metadata, workspace, cx).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DraftKind {
    WithContent,
    Empty,
}

#[derive(Clone)]
struct ThreadEntry {
    metadata: ThreadMetadata,
    icon: IconName,
    icon_from_external_svg: Option<SharedString>,
    status: AgentThreadStatus,
    workspace: ThreadEntryWorkspace,
    is_live: bool,
    is_background: bool,
    is_title_generating: bool,
    draft: Option<DraftKind>,
    highlight_positions: Vec<usize>,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    diff_stats: DiffStats,
}

#[derive(Clone)]
struct TerminalEntry {
    metadata: TerminalThreadMetadata,
    workspace: ThreadEntryWorkspace,
    worktrees: Vec<ThreadItemWorktreeInfo>,
    has_notification: bool,
    highlight_positions: Vec<usize>,
}

impl ThreadEntry {
    /// Updates this thread entry with active thread information.
    ///
    /// The existing [`ThreadEntry`] was likely deserialized from the database
    /// but if we have a correspond thread already loaded we want to apply the
    /// live information.
    fn apply_active_info(&mut self, info: &ActiveThreadInfo) {
        self.metadata.title = Some(info.title.clone());
        self.status = info.status;
        self.icon = info.icon;
        self.icon_from_external_svg = info.icon_from_external_svg.clone();
        self.is_live = true;
        self.is_background = info.is_background;
        self.is_title_generating = info.is_title_generating;
        self.diff_stats = info.diff_stats;
    }
}

#[derive(Clone)]
enum ListEntry {
    ProjectHeader {
        key: ProjectGroupKey,
        label: SharedString,
        highlight_positions: Vec<usize>,
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        has_threads: bool,
    },
    Thread(Arc<ThreadEntry>),
    Terminal(TerminalEntry),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameTarget {
    Thread(ThreadId),
    Terminal(TerminalId),
}

impl RenameTarget {
    fn from_entry(entry: &ListEntry) -> Option<(Self, SharedString)> {
        match entry {
            ListEntry::Thread(thread) => Some((
                Self::Thread(thread.metadata.thread_id),
                thread.metadata.display_title(),
            )),
            ListEntry::Terminal(terminal) => Some((
                Self::Terminal(terminal.metadata.terminal_id),
                terminal.metadata.editable_title(),
            )),
            ListEntry::ProjectHeader { .. } => None,
        }
    }
}

#[derive(Clone)]
enum ActivatableEntry {
    Thread {
        metadata: ThreadMetadata,
    },
    Terminal {
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
    },
}

impl ActivatableEntry {
    fn from_list_entry(entry: &ListEntry, cx: &App) -> Option<Self> {
        match entry {
            ListEntry::Thread(thread) => Some(Self::Thread {
                metadata: thread.metadata.clone(),
            }),
            ListEntry::Terminal(terminal)
                if terminal
                    .workspace
                    .can_access_terminal(&terminal.metadata, cx) =>
            {
                Some(Self::Terminal {
                    metadata: terminal.metadata.clone(),
                    workspace: terminal.workspace.clone(),
                })
            }
            ListEntry::ProjectHeader { .. } | ListEntry::Terminal(_) => None,
        }
    }
}

#[cfg(test)]
impl ListEntry {
    fn session_id(&self) -> Option<&acp::SessionId> {
        match self {
            ListEntry::Thread(thread_entry) => thread_entry.metadata.session_id.as_ref(),
            ListEntry::Terminal(_) | ListEntry::ProjectHeader { .. } => None,
        }
    }

    fn reachable_workspaces<'a>(
        &'a self,
        multi_workspace: &'a workspace::MultiWorkspace,
        cx: &'a App,
    ) -> Vec<Entity<Workspace>> {
        match self {
            ListEntry::Thread(thread) => match &thread.workspace {
                ThreadEntryWorkspace::Open(ws) => vec![ws.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::Terminal(terminal) => match &terminal.workspace {
                ThreadEntryWorkspace::Open(workspace) => vec![workspace.clone()],
                ThreadEntryWorkspace::Closed { .. } => Vec::new(),
            },
            ListEntry::ProjectHeader { key, .. } => multi_workspace
                .workspaces_for_project_group(key, cx)
                .cloned()
                .collect(),
        }
    }
}

impl From<ThreadEntry> for ListEntry {
    fn from(thread: ThreadEntry) -> Self {
        ListEntry::Thread(Arc::new(thread))
    }
}

impl From<TerminalEntry> for ListEntry {
    fn from(terminal: TerminalEntry) -> Self {
        ListEntry::Terminal(terminal)
    }
}

#[derive(Default)]
struct SidebarContents {
    entries: Vec<ListEntry>,
    notified_threads: HashSet<agent_ui::ThreadId>,
    notified_terminals: HashSet<TerminalId>,
    project_header_indices: Vec<usize>,
    has_open_projects: bool,
}

/// Identity-and-layout key for a [`ListEntry`] used to preserve measured list items
/// across rebuilds. Equal shapes must render to the same height; add any new
/// height-affecting state here.
#[derive(Debug, PartialEq, Eq)]
enum EntryShape {
    ProjectHeader {
        key: ProjectGroupKey,
        // Toggles the "No threads yet" empty-state row when not collapsed.
        has_threads: bool,
        // Determines whether the "No threads yet" row is rendered (only shown when
        // `!is_collapsed && !has_threads`).
        is_collapsed: bool,
    },
    Thread(ThreadId),
    Terminal(TerminalId),
}

impl SidebarContents {
    fn is_thread_notified(&self, thread_id: &agent_ui::ThreadId) -> bool {
        self.notified_threads.contains(thread_id)
    }

    fn is_terminal_notified(&self, terminal_id: TerminalId) -> bool {
        self.notified_terminals.contains(&terminal_id)
    }
}

// TODO: The mapping from workspace root paths to git repositories needs a
// unified approach across the codebase: this function, `AgentPanel::classify_worktrees`,
// thread persistence (which PathList is saved to the database), and thread
// querying (which PathList is used to read threads back). All of these need
// to agree on how repos are resolved for a given workspace, especially in
// multi-root and nested-repo configurations.
fn root_repository_snapshots(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = project::git_store::RepositorySnapshot> {
    let path_list = workspace_path_list(workspace, cx);
    let project = workspace.read(cx).project().read(cx);
    project.repositories(cx).values().filter_map(move |repo| {
        let snapshot = repo.read(cx).snapshot();
        let is_root = path_list
            .paths()
            .iter()
            .any(|p| p.as_path() == snapshot.work_directory_abs_path.as_ref());
        is_root.then_some(snapshot)
    })
}

fn workspace_path_list(workspace: &Entity<Workspace>, cx: &App) -> PathList {
    PathList::new(&workspace.read(cx).root_paths(cx))
}

fn workspace_matches_thread(
    workspace: &Entity<Workspace>,
    thread: &ThreadMetadata,
    cx: &App,
) -> bool {
    if workspace_path_list(workspace, cx) != *thread.folder_paths() {
        return false;
    }

    let project = workspace.read(cx).project().read(cx);
    if project.is_via_collab() {
        return false;
    }
    let connection = project.remote_connection_options(cx);
    if thread.remote_connection.is_none() && !project.is_local() {
        return false;
    }
    if !thread.matches_remote_connection(connection) {
        return false;
    }

    let (Some(RemoteConnectionOptions::Ssh(live)), Some(saved @ RemoteConnectionOptions::Ssh(_))) =
        (connection, thread.remote_connection.as_ref())
    else {
        return true;
    };
    matches!(
        recent_projects::restore_project_group_connection_options(saved.clone(), cx),
        Ok(RemoteConnectionOptions::Ssh(saved)) if workspace::matches_ssh_route(live, &saved)
    )
}

fn linked_worktree_path_lists_for_workspaces(
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Vec<PathList> {
    let mut linked_worktree_paths = Vec::new();
    for workspace in workspaces {
        if workspace.read(cx).visible_worktrees(cx).count() != 1 {
            continue;
        }
        for snapshot in root_repository_snapshots(workspace, cx) {
            linked_worktree_paths.extend(
                snapshot.linked_worktrees().iter().map(|linked_worktree| {
                    PathList::new(std::slice::from_ref(&linked_worktree.path))
                }),
            );
        }
    }

    linked_worktree_paths.sort_by(|a, b| a.paths()[0].cmp(&b.paths()[0]));
    linked_worktree_paths
}

#[cfg(test)]
fn workspace_has_terminal_except(
    workspace: &Entity<Workspace>,
    except_terminal_id: Option<TerminalId>,
    cx: &App,
) -> bool {
    if workspace_has_live_terminal_except(workspace, except_terminal_id, cx) {
        return true;
    }
    let path_list = workspace_path_list(workspace, cx);
    let remote_connection = workspace
        .read(cx)
        .project()
        .read(cx)
        .remote_connection_options(cx);
    TerminalThreadMetadataStore::try_global(cx).is_some_and(|store| {
        store
            .read(cx)
            .entries_for_path(&path_list, remote_connection)
            .any(|terminal| except_terminal_id != Some(terminal.terminal_id))
    })
}

#[cfg(test)]
fn workspace_has_live_terminal_except(
    workspace: &Entity<Workspace>,
    except_terminal_id: Option<TerminalId>,
    cx: &App,
) -> bool {
    workspace
        .read(cx)
        .panel::<AgentPanel>(cx)
        .is_some_and(|panel| {
            panel
                .read(cx)
                .has_live_nonpersistent_terminal(except_terminal_id, cx)
        })
}

#[cfg(test)]
fn path_is_referenced_by_terminal_for_archive(
    path: &Path,
    remote_connection: Option<&RemoteConnectionOptions>,
    except_terminal_id: Option<TerminalId>,
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> bool {
    TerminalThreadMetadataStore::try_global(cx).is_some_and(|store| {
        store
            .read(cx)
            .path_is_referenced_by_terminal(except_terminal_id, path, remote_connection)
    }) || workspaces
        .iter()
        .filter(|workspace| {
            thread_worktree_archive::archive_root_owner_matches(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
                remote_connection,
            )
        })
        .filter_map(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
        .any(|panel| {
            panel
                .read(cx)
                .has_live_terminal_for_worktree(path, except_terminal_id, cx)
        })
}

fn begin_terminal_close(terminal_id: TerminalId, cx: &mut App) -> bool {
    TerminalThreadMetadataStore::try_global(cx).is_some_and(|store| {
        store.update(cx, |store, _| store.begin_intentional_close(terminal_id))
    })
}

fn complete_terminal_close_metadata(terminal_id: TerminalId, succeeded: bool, cx: &mut App) {
    if let Some(store) = TerminalThreadMetadataStore::try_global(cx) {
        store.update(cx, |store, cx| {
            store.complete_intentional_close(terminal_id, succeeded, cx)
        });
    }
}

fn legacy_delta_main_paths(worktree_paths: &WorktreePaths) -> Option<PathList> {
    let legacy_main_path = |main_path: &PathBuf, folder_path: &PathBuf| {
        let clone = worktree_paths.delta_clone(folder_path)?;
        let legacy_main_path =
            project::repo_identity_path(&clone.path, util::paths::PathStyle::local());
        (legacy_main_path != main_path.as_path()).then(|| legacy_main_path.to_path_buf())
    };
    worktree_paths
        .ordered_pairs()
        .any(|(main_path, folder_path)| legacy_main_path(main_path, folder_path).is_some())
        .then(|| {
            PathList::new(
                &worktree_paths
                    .ordered_pairs()
                    .map(|(main_path, folder_path)| {
                        legacy_main_path(main_path, folder_path)
                            .unwrap_or_else(|| main_path.clone())
                    })
                    .collect::<Vec<_>>(),
            )
        })
}

fn regroup_unused_legacy_delta_project_groups(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut App,
) {
    let thread_store = ThreadMetadataStore::global(cx);
    let terminal_store = TerminalThreadMetadataStore::global(cx);
    // Before both stores load, every legacy header looks unused and would be replaced.
    if !thread_store.read(cx).is_loaded() || !terminal_store.read(cx).is_loaded() {
        return;
    }
    let regrouped = {
        let multi_workspace = multi_workspace.read(cx);
        let thread_store = thread_store.read(cx);
        let terminal_store = terminal_store.read(cx);
        let unused_keys = multi_workspace
            .project_group_keys()
            .into_iter()
            .filter(|key| {
                key.host().is_none()
                    && multi_workspace
                        .workspaces_for_project_group(key, cx)
                        .next()
                        .is_none()
                    && thread_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
                    && terminal_store
                        .entries_for_main_worktree_path(key.path_list(), None)
                        .next()
                        .is_none()
            })
            .collect::<Vec<_>>();
        if unused_keys.is_empty() {
            return;
        }
        let mut group_paths_by_legacy_paths = HashMap::<PathList, Vec<PathList>>::default();
        let saved_paths = thread_store
            .entries()
            .filter(|thread| thread.remote_connection.is_none() && !thread.archived)
            .map(|thread| &thread.worktree_paths)
            .chain(
                terminal_store
                    .entries()
                    .filter(|terminal| terminal.remote_connection.is_none())
                    .map(|terminal| &terminal.worktree_paths),
            )
            .filter_map(|worktree_paths| {
                Some((
                    legacy_delta_main_paths(worktree_paths)?,
                    worktree_paths.main_worktree_path_list().clone(),
                ))
            });
        let open_paths = multi_workspace
            .workspaces()
            .filter(|workspace| workspace.read(cx).project().read(cx).is_local())
            .map(|workspace| {
                (
                    git_project_group_key(workspace, cx).path_list().clone(),
                    workspace.read(cx).project_group_key(cx).path_list().clone(),
                )
            })
            .filter(|(git_paths, group_paths)| git_paths != group_paths);
        for (legacy_paths, group_paths) in saved_paths.chain(open_paths) {
            let group_paths_for_legacy_paths =
                group_paths_by_legacy_paths.entry(legacy_paths).or_default();
            if !group_paths_for_legacy_paths.contains(&group_paths) {
                group_paths_for_legacy_paths.push(group_paths);
            }
        }
        unused_keys
            .into_iter()
            .filter_map(|key| {
                let group_paths = group_paths_by_legacy_paths.get(key.path_list())?;
                let mut group_keys = group_paths
                    .iter()
                    .map(|group_paths| ProjectGroupKey::new(None, group_paths.clone()))
                    .collect::<Vec<_>>();
                group_keys.sort_by(|a, b| a.path_list().paths().cmp(b.path_list().paths()));
                Some((key, group_keys))
            })
            .collect::<Vec<_>>()
    };
    if regrouped.is_empty() {
        return;
    }
    multi_workspace.update(cx, |multi_workspace, cx| {
        for (legacy_key, group_keys) in regrouped {
            multi_workspace.replace_project_group(&legacy_key, group_keys, cx);
        }
    });
}

fn git_project_group_key(workspace: &Entity<Workspace>, cx: &App) -> ProjectGroupKey {
    let project = workspace.read(cx).project().read(cx);
    ProjectGroupKey::from_worktree_paths(
        &project.git_worktree_paths(cx),
        project.remote_connection_options(cx).cloned(),
    )
}

fn worktree_creation_base_workspaces(
    project_group_key: &ProjectGroupKey,
    active_workspace: Option<&Entity<Workspace>>,
    open_workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Vec<(Entity<Workspace>, bool)> {
    let mut git_project_group_keys = Vec::new();
    let mut base_workspaces = Vec::new();
    if let Some(active_workspace) =
        active_workspace.filter(|workspace| open_workspaces.contains(workspace))
    {
        git_project_group_keys.push(git_project_group_key(active_workspace, cx));
        base_workspaces.push(active_workspace.clone());
    } else {
        for workspace in open_workspaces {
            let git_project_group_key = git_project_group_key(workspace, cx);
            if !git_project_group_keys.contains(&git_project_group_key) {
                git_project_group_keys.push(git_project_group_key);
                base_workspaces.push(workspace.clone());
            }
        }
    }
    let names_every_base_workspace = base_workspaces.len() > 1;
    base_workspaces
        .into_iter()
        .zip(git_project_group_keys)
        .map(|(base_workspace, git_project_group_key)| {
            let is_named =
                names_every_base_workspace || git_project_group_key != *project_group_key;
            (base_workspace, is_named)
        })
        .collect()
}

fn root_paths_tooltip(root_paths: impl IntoIterator<Item = impl AsRef<Path>>) -> SharedString {
    root_paths
        .into_iter()
        .map(|root_path| root_path.as_ref().compact().to_string_lossy().into_owned())
        .join("\n")
        .into()
}

// Enter runs an entry's handler while the menu is being updated, so dismissing it directly would panic.
fn defer_menu_dismissal(menu: &WeakEntity<ContextMenu>, window: &mut Window, cx: &mut App) {
    let menu = menu.clone();
    window.defer(cx, move |_, cx| {
        menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    });
}

fn worktree_picker_workspace(
    multi_workspace: &MultiWorkspace,
    project_group_key: &ProjectGroupKey,
    cx: &App,
) -> Option<Entity<Workspace>> {
    if !ProjectSettings::get_global(cx).git.enabled.status {
        return None;
    }
    let has_worktree_picker = |workspace: &Entity<Workspace>| {
        let project = workspace.read(cx).project().read(cx);
        !project.is_via_collab()
            && !project.is_disconnected(cx)
            && project.active_repository(cx).is_some()
    };
    multi_workspace
        .last_active_workspace_for_group(project_group_key, cx)
        .filter(&has_worktree_picker)
        .or_else(|| {
            multi_workspace
                .workspaces_for_project_group(project_group_key, cx)
                .find(|workspace| has_worktree_picker(workspace))
                .cloned()
        })
}

fn open_worktree_picker(
    multi_workspace: &WeakEntity<MultiWorkspace>,
    project_group_key: &ProjectGroupKey,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(multi_workspace) = multi_workspace.upgrade() else {
        return;
    };
    let Some(workspace) =
        worktree_picker_workspace(multi_workspace.read(cx), project_group_key, cx)
    else {
        return;
    };
    multi_workspace.update(cx, |multi_workspace, cx| {
        if multi_workspace.workspace() != &workspace {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        }
    });
    workspace.update(cx, |workspace, cx| {
        if workspace.active_modal::<WorktreePicker>(cx).is_some() {
            workspace.hide_modal(window, cx);
        }
        let project = workspace.project().clone();
        let workspace_handle = workspace.weak_handle();
        let focused_dock = workspace.focused_dock_position(window, cx);
        workspace.toggle_modal(window, cx, |window, cx| {
            WorktreePicker::new_modal(project, workspace_handle, focused_dock, window, cx)
        });
    });
}

fn apply_worktree_label_mode(
    mut worktrees: Vec<ThreadItemWorktreeInfo>,
    mode: AgentThreadWorktreeLabel,
) -> Vec<ThreadItemWorktreeInfo> {
    match mode {
        AgentThreadWorktreeLabel::Both => {}
        AgentThreadWorktreeLabel::Worktree => {
            for wt in &mut worktrees {
                wt.branch_name = None;
            }
        }
        AgentThreadWorktreeLabel::Branch => {
            for wt in &mut worktrees {
                // Fall back to showing the worktree name when no branch is
                // known; an empty chip would be worse than a mismatched icon.
                if wt.branch_name.is_some() {
                    wt.worktree_name = None;
                }
            }
        }
    }
    worktrees
}

fn restore_project_group_host(
    key: &ProjectGroupKey,
    cx: &App,
) -> anyhow::Result<Option<RemoteConnectionOptions>> {
    key.host()
        .cloned()
        .map(|options| recent_projects::restore_project_group_connection_options(options, cx))
        .transpose()
}

fn restore_archived_worktree_remote_connection(
    remote_connection: Option<RemoteConnectionOptions>,
    cx: &App,
) -> anyhow::Result<Option<RemoteConnectionOptions>> {
    remote_connection
        .map(|options| recent_projects::restore_project_group_connection_options(options, cx))
        .transpose()
}

/// Opens a remote connection with the workspace's authentication UI.
fn connect_remote(
    modal_workspace: Entity<Workspace>,
    connection_options: RemoteConnectionOptions,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> gpui::Task<anyhow::Result<Option<Entity<remote::RemoteClient>>>> {
    remote_connection::connect_with_modal(&modal_workspace, connection_options, window, cx)
}

// Per-project-group cache of the remote default branch, used to populate the
// "Create New Worktree" submenu without doing git I/O while the menu is open.
enum DefaultBranchCache {
    Pending,
    Resolved(Option<RemoteBranchName>),
}

// Mirrors the behavior of the worktree picker's "Create new worktree" entries.
fn create_worktree_in_workspace(
    workspace: &Entity<Workspace>,
    branch_target: NewWorktreeBranchTarget,
    window: &mut Window,
    cx: &mut App,
) {
    workspace.update(cx, |workspace, cx| {
        let focused_dock = workspace.focused_dock_position(window, cx);
        git_ui_core::worktree_service::handle_create_worktree(
            workspace,
            &CreateWorktree {
                worktree_name: None,
                branch_target,
            },
            window,
            focused_dock,
            cx,
        );
    });
}

struct ArchiveRestoreTask {
    _task: Task<()>,
    cancel: Option<async_channel::Sender<()>>,
    connection_modal: Option<(Entity<Workspace>, EntityId)>,
}

/// The sidebar re-derives its entire entry list from scratch on every
/// change via `update_entries` → `rebuild_contents`. Avoid adding
/// incremental or inter-event coordination state — if something can
/// be computed from the current world state, compute it in the rebuild.
pub struct Sidebar {
    multi_workspace: WeakEntity<MultiWorkspace>,
    width: Pixels,
    /// Whether `width` came from the user rather than from
    /// `agent.threads_sidebar.default_width`. Only a user-chosen width is persisted, so
    /// that changing the setting is not overridden by a width the user never
    /// picked. Serialization runs on many triggers besides resizing.
    width_set_by_user: bool,
    focus_handle: FocusHandle,
    filter_editor: Entity<Editor>,
    rename_editor: Entity<Editor>,
    list_state: ListState,
    contents: SidebarContents,
    /// The index of the list item that currently has the keyboard focus
    ///
    /// Note: This is NOT the same as the active item.
    selection: Option<usize>,
    /// Tracks which sidebar entry is currently active (highlighted).
    active_entry: Option<ActiveEntry>,
    hovered_thread_index: Option<usize>,
    rename_target: Option<RenameTarget>,
    /// Threads in the database-backed regeneration path need their own loading
    /// state because they do not have a live `agent::Thread` to report it.
    regenerating_titles: HashMap<ThreadId, Task<()>>,
    /// Starting a rename must seed the current title into the title editor,
    /// so this prevents that BufferEdited event from being interpreted as user input.
    suppress_next_rename_edit: bool,

    /// Updated only in response to explicit user actions (clicking a
    /// thread, confirming in the thread switcher, etc.) — never from
    /// background data changes. Used to sort the thread switcher popup.
    thread_last_accessed: HashMap<ThreadId, DateTime<Utc>>,
    terminal_last_accessed: HashMap<TerminalId, DateTime<Utc>>,
    thread_switcher: Option<Entity<ThreadSwitcher>>,
    _thread_switcher_subscriptions: Vec<gpui::Subscription>,
    pending_thread_activation: Option<agent_ui::ThreadId>,
    /// Persists live thread statuses across rebuilds so that Running→Completed
    /// transitions can be detected even when the group is collapsed (and
    /// thread entries are not present in the list).
    live_thread_statuses: HashMap<acp::SessionId, (AgentThreadStatus, ThreadId)>,
    /// Remembers whether each draft last rendered as empty or with content so
    /// that when a draft that was empty gains content again, we refresh
    /// its interaction time.
    draft_kinds: HashMap<ThreadId, DraftKind>,
    view: SidebarView,
    restoring_tasks: HashMap<ThreadId, ArchiveRestoreTask>,
    recent_projects_popover_handle: PopoverMenuHandle<SidebarRecentProjects>,
    project_header_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    project_header_new_thread_menu_handles: HashMap<usize, PopoverMenuHandle<ContextMenu>>,
    worktree_default_branches: HashMap<ProjectGroupKey, DefaultBranchCache>,
    _subscriptions: Vec<gpui::Subscription>,
    agent_panel_subscriptions: HashMap<gpui::EntityId, gpui::Subscription>,
    _draft_editor_observations: Vec<gpui::Subscription>,
    update_task: Option<Task<()>>,
    /// For the thread import banners, if there is just one we show "Import
    /// Threads" but if we are showing both the external agents and other
    /// channels import banners then we change the text to disambiguate the
    /// buttons. This field tracks whether we were using verbose labels so they
    /// can stay stable after dismissing one of the banners.
    import_banners_use_verbose_labels: Option<bool>,
    /// Display names of other release channels that have threads available to
    /// import.
    cross_channel_import_channels: Vec<SharedString>,
    /// The unified session tab rows the agent panel shows in place of its title
    /// while `agent.threads_sidebar.in_agent_panel` is on; created on first use.
    agent_panel_tabs_row: Option<Entity<ThreadTabsRow>>,
    /// Tracks workspaces already inspected for the `in_agent_panel` 0-session prompt
    /// so we ask at most once per added workspace.
    prompted_new_project_workspaces: HashSet<EntityId>,
    /// Workspaces added via `MultiWorkspaceEvent::WorkspaceAdded` before their
    /// `AgentPanel` was attached or while inactive.
    pending_new_project_session_checks: HashSet<EntityId>,
    /// Tracks the last workspace ID emitted via `SidebarEvent::ActiveSessionChanged`
    /// so rootless scratch delegation refreshes only on real transitions.
    last_notified_active_session_workspace: Option<EntityId>,
}

impl Drop for Sidebar {
    fn drop(&mut self) {
        for (_, restore) in self.restoring_tasks.drain() {
            if let Some(cancel) = restore.cancel {
                drop(cancel);
                // Keep the restore guard alive until the worker settles.
                restore._task.detach();
            }
        }
    }
}

impl Sidebar {
    fn restore_project_group_host_for_open(
        &self,
        key: &ProjectGroupKey,
        displayed_workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Option<Option<RemoteConnectionOptions>> {
        match restore_project_group_host(key, cx) {
            Ok(host) => Some(host),
            Err(error) => {
                displayed_workspace.update(cx, |workspace, cx| {
                    workspace.show_error(error.to_string(), cx);
                });
                None
            }
        }
    }

    pub fn new(
        multi_workspace: Entity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, Self::focus_in)
            .detach();

        AgentThreadWorktreeLabelFlag::watch(cx);

        let mut previous_default_width =
            AgentSettings::get_global(cx).threads_sidebar.default_width;
        let mut previous_in_agent_panel = Self::in_agent_panel(cx);
        cx.observe_global::<SettingsStore>(move |this, cx| {
            let width = AgentSettings::get_global(cx).threads_sidebar.default_width;
            if previous_default_width != width {
                previous_default_width = width;
                this.set_width(None, cx);
                this.serialize(cx);
            }
            // Collapsed groups and the filter query only apply to the sidebar's own list.
            let in_agent_panel = Self::in_agent_panel(cx);
            if previous_in_agent_panel != in_agent_panel {
                previous_in_agent_panel = in_agent_panel;
                this.schedule_update_entries(false, cx);
            }
        })
        .detach();

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search threads…", window, cx);
            editor
        });
        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));

        cx.subscribe_in(
            &multi_workspace,
            window,
            |this, _multi_workspace, event: &MultiWorkspaceEvent, window, cx| match event {
                MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } => {
                    this.sync_active_entry_from_active_workspace(cx);
                    this.replace_archived_panel_thread(window, cx);
                    if let Some(active_ws) = this.active_workspace(cx)
                        && this
                            .pending_new_project_session_checks
                            .contains(&active_ws.entity_id())
                    {
                        this.schedule_new_project_session_check(&active_ws, window, cx);
                    }
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::WorkspaceAdded(workspace) => {
                    this.subscribe_to_workspace(workspace, window, cx);
                    this.schedule_new_project_session_check(workspace, window, cx);
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::WorkspaceRemoved(workspace_id) => {
                    this.agent_panel_subscriptions.remove(workspace_id);
                    this.prompted_new_project_workspaces.remove(workspace_id);
                    this.pending_new_project_session_checks.remove(workspace_id);
                    if this
                        .active_entry
                        .as_ref()
                        .is_some_and(|entry| entry.workspace().entity_id() == *workspace_id)
                    {
                        this.active_entry = None;
                        this.notify_if_active_session_workspace_changed(cx);
                    }
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::ProjectGroupsChanged => {
                    this.schedule_update_entries(false, cx);
                }
                MultiWorkspaceEvent::SidebarChanged => {}
            },
        )
        .detach();

        cx.subscribe(&filter_editor, |this: &mut Self, _, event, cx| {
            if let editor::EditorEvent::BufferEdited = event {
                let query = this.filter_editor.read(cx).text(cx);
                if !query.is_empty() {
                    this.selection.take();
                }
                this.schedule_update_entries(!query.is_empty(), cx);
            }
        })
        .detach();

        cx.subscribe_in(
            &rename_editor,
            window,
            |this, title_editor, event, window, cx| {
                this.handle_rename_editor_event(title_editor, event, window, cx);
            },
        )
        .detach();

        cx.observe(&ThreadMetadataStore::global(cx), |this, _store, cx| {
            this.schedule_update_entries(false, cx);
        })
        .detach();
        cx.subscribe(
            &ThreadMetadataStore::global(cx),
            |this, _, event: &ThreadTitleChanged, cx| {
                if event.stored_title.is_none()
                    && this.regenerating_titles.remove(&event.thread_id).is_some()
                {
                    cx.notify();
                }
            },
        )
        .detach();
        cx.on_release(|this, _| {
            for (_, generation) in this.regenerating_titles.drain() {
                generation.detach();
            }
        })
        .detach();

        cx.observe(
            &TerminalThreadMetadataStore::global(cx),
            |this, _store, cx| {
                this.schedule_update_entries(false, cx);
            },
        )
        .detach();

        let channels_with_threads = channels_with_threads(cx);
        cx.spawn(async move |this, cx| {
            let channels = channels_with_threads.await;
            this.update(cx, |this, cx| {
                this.cross_channel_import_channels = channels;
                cx.notify();
            })
            .ok();
        })
        .detach();

        let deferred_multi_workspace = multi_workspace.downgrade();
        cx.defer_in(window, move |this, window, cx| {
            if let Some(multi_workspace) = deferred_multi_workspace.upgrade() {
                let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
                for workspace in &workspaces {
                    // Initial workspaces open before Sidebar::new rely on serialized panel
                    // restoration and intentionally do not auto-open the new-folder picker.
                    this.subscribe_to_workspace(workspace, window, cx);
                }
            }
            this.schedule_update_entries(false, cx);
        });

        Self {
            multi_workspace: multi_workspace.downgrade(),
            width: AgentSettings::get_global(cx).threads_sidebar.default_width,
            width_set_by_user: false,
            focus_handle,
            filter_editor,
            rename_editor,
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(1000.)),
            contents: SidebarContents::default(),
            selection: None,
            active_entry: None,
            hovered_thread_index: None,
            rename_target: None,
            regenerating_titles: HashMap::default(),
            suppress_next_rename_edit: false,

            thread_last_accessed: HashMap::new(),
            terminal_last_accessed: HashMap::new(),
            thread_switcher: None,
            _thread_switcher_subscriptions: Vec::new(),
            pending_thread_activation: None,
            live_thread_statuses: HashMap::new(),
            draft_kinds: HashMap::new(),
            view: SidebarView::default(),
            restoring_tasks: HashMap::new(),
            recent_projects_popover_handle: PopoverMenuHandle::default(),
            project_header_menu_handles: HashMap::new(),
            project_header_new_thread_menu_handles: HashMap::new(),
            worktree_default_branches: HashMap::new(),
            _subscriptions: Vec::new(),
            agent_panel_subscriptions: HashMap::new(),
            _draft_editor_observations: Vec::new(),
            update_task: None,
            import_banners_use_verbose_labels: None,
            cross_channel_import_channels: Vec::new(),
            agent_panel_tabs_row: None,
            prompted_new_project_workspaces: HashSet::new(),
            pending_new_project_session_checks: HashSet::new(),
            last_notified_active_session_workspace: None,
        }
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        cx.emit(workspace::SidebarEvent::SerializeNeeded);
    }

    fn in_agent_panel(cx: &App) -> bool {
        workspace::threads_sidebar_in_agent_panel(cx)
    }

    fn is_group_collapsed(&self, key: &ProjectGroupKey, cx: &App) -> bool {
        // The agent panel shows every thread of the active project.
        if Self::in_agent_panel(cx) {
            return false;
        }
        self.multi_workspace
            .upgrade()
            .and_then(|mw| {
                mw.read(cx)
                    .group_state_by_key(key)
                    .map(|state| !state.expanded)
            })
            .unwrap_or(false)
    }

    fn set_group_expanded(&self, key: &ProjectGroupKey, expanded: bool, cx: &mut Context<Self>) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                if let Some(state) = mw.group_state_by_key_mut(key) {
                    state.expanded = expanded;
                }
                mw.serialize(cx);
            });
        }
    }

    fn is_active_workspace(&self, workspace: &Entity<Workspace>, cx: &App) -> bool {
        self.multi_workspace
            .upgrade()
            .map_or(false, |mw| mw.read(cx).workspace() == workspace)
    }

    fn subscribe_to_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        if project.read(cx).is_via_collab() {
            return;
        }

        cx.subscribe_in(
            &project,
            window,
            |this, project, event, _window, cx| match event {
                ProjectEvent::WorktreeAdded(_)
                | ProjectEvent::WorktreeRemoved(_)
                | ProjectEvent::WorktreeOrderChanged => {
                    this.schedule_update_entries(false, cx);
                }
                ProjectEvent::WorktreePathsChanged { old_worktree_paths } => {
                    this.move_entry_paths(project, old_worktree_paths, cx);
                    this.schedule_update_entries(false, cx);
                }
                _ => {}
            },
        )
        .detach();

        let git_store = workspace.read(cx).project().read(cx).git_store().clone();
        cx.subscribe_in(
            &git_store,
            window,
            |this, _, event: &project::git_store::GitStoreEvent, _window, cx| {
                if matches!(
                    event,
                    project::git_store::GitStoreEvent::RepositoryUpdated(
                        _,
                        project::git_store::RepositoryEvent::GitWorktreeListChanged
                            | project::git_store::RepositoryEvent::HeadChanged,
                        _,
                    )
                ) {
                    this.schedule_update_entries(false, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            workspace,
            window,
            move |this, workspace, event: &workspace::Event, window, cx| {
                if let workspace::Event::PanelAdded(view) = event {
                    if let Ok(agent_panel) = view.clone().downcast::<AgentPanel>() {
                        this.subscribe_to_agent_panel(&workspace, &agent_panel, window, cx);
                        if this
                            .pending_new_project_session_checks
                            .remove(&workspace.entity_id())
                        {
                            this.schedule_new_project_session_check(&workspace, window, cx);
                        }
                        this.schedule_update_entries(false, cx);
                    }
                }
            },
        )
        .detach();

        self.observe_docks(workspace, cx);

        if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
            self.subscribe_to_agent_panel(workspace, &agent_panel, window, cx);
            if Self::in_agent_panel(cx) {
                self.sync_active_entry_from_panel(&agent_panel, cx);
            }
        }
    }

    fn move_entry_paths(
        &mut self,
        project: &Entity<project::Project>,
        old_paths: &WorktreePaths,
        cx: &mut Context<Self>,
    ) {
        if project.read(cx).is_via_collab() {
            return;
        }

        let new_paths = project.read(cx).worktree_paths(cx);
        let old_folder_paths = old_paths.folder_path_list().clone();

        let added_pairs: Vec<_> = new_paths
            .ordered_pairs()
            .filter(|(main, folder)| {
                !old_paths
                    .ordered_pairs()
                    .any(|(old_main, old_folder)| old_main == *main && old_folder == *folder)
                    || old_paths.delta_clone(folder) != new_paths.delta_clone(folder)
            })
            .map(|(main, folder)| {
                (
                    main.clone(),
                    folder.clone(),
                    new_paths.delta_clone(folder).cloned(),
                )
            })
            .collect();

        let new_folder_paths = new_paths.folder_path_list();
        let removed_folder_paths: Vec<PathBuf> = old_folder_paths
            .paths()
            .iter()
            .filter(|p| !new_folder_paths.paths().contains(p))
            .cloned()
            .collect();

        if added_pairs.is_empty() && removed_folder_paths.is_empty() {
            return;
        }

        let remote_connection = project.read(cx).remote_connection_options(cx).cloned();
        let apply_path_changes = |paths: &mut WorktreePaths| {
            for (main_path, folder_path, clone) in &added_pairs {
                paths.add_path(main_path, folder_path);
                paths.set_delta_clone(folder_path, clone.clone());
            }
            for path in &removed_folder_paths {
                paths.remove_folder_path(path);
            }
        };
        ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            store.change_worktree_paths(
                &old_folder_paths,
                remote_connection.as_ref(),
                &apply_path_changes,
                store_cx,
            );
        });
        TerminalThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            store.change_worktree_paths(
                &old_folder_paths,
                remote_connection.as_ref(),
                &apply_path_changes,
                store_cx,
            );
        });
    }

    fn move_saved_entries_of_open_checkouts(
        &mut self,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut Context<Self>,
    ) {
        let projects = multi_workspace
            .read(cx)
            .workspaces()
            .map(|workspace| workspace.read(cx).project().clone())
            .collect::<Vec<_>>();
        for project in projects {
            let git_worktree_paths = project.read(cx).git_worktree_paths(cx);
            if git_worktree_paths != project.read(cx).worktree_paths(cx) {
                self.move_entry_paths(&project, &git_worktree_paths, cx);
            }
        }
    }

    fn subscribe_to_agent_panel(
        &mut self,
        workspace: &Entity<Workspace>,
        agent_panel: &Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace_id = workspace.entity_id();
        let workspace = workspace.downgrade();
        let window_id = window.window_handle().window_id();
        agent_panel.update(cx, |panel, _| {
            panel.set_terminal_close_sidebar_window(window_id);
        });
        let subscription = cx.subscribe_in(
            agent_panel,
            window,
            move |this, agent_panel, event: &AgentPanelEvent, window, cx| match event {
                AgentPanelEvent::ActiveViewChanged
                | AgentPanelEvent::ActiveViewFocused
                | AgentPanelEvent::EntryChanged => {
                    this.sync_active_entry_from_panel(agent_panel, cx);
                    this.schedule_update_entries(false, cx);
                }
                AgentPanelEvent::TerminalCloseRequested { metadata } => {
                    if let Some(workspace) = workspace.upgrade()
                        && workspace.read(cx).multi_workspace() == Some(&this.multi_workspace)
                    {
                        this.close_terminal(
                            metadata,
                            &ThreadEntryWorkspace::Open(workspace),
                            window,
                            cx,
                        );
                    }
                }
                AgentPanelEvent::ThreadInteracted { thread_id } => {
                    this.record_thread_interacted(thread_id, cx);
                    this.schedule_update_entries(false, cx);
                }
            },
        );
        self.agent_panel_subscriptions
            .insert(workspace_id, subscription);
    }

    fn sync_active_entry_from_active_workspace(&mut self, cx: &App) {
        let Some(active_workspace) = self.active_workspace(cx) else {
            return;
        };
        if Self::in_agent_panel(cx)
            && active_workspace.read(cx).project_group_key(cx).is_empty()
            && active_workspace.read(cx).project().read(cx).is_local()
        {
            // Keep the last project session active while viewing a rootless local scratch file.
            return;
        }
        let panel = active_workspace.read(cx).panel::<AgentPanel>(cx);
        if let Some(panel) = panel {
            self.sync_active_entry_from_panel(&panel, cx);
        }
    }

    fn notify_if_active_session_workspace_changed(&mut self, cx: &mut Context<Self>) {
        let current = self
            .active_entry
            .as_ref()
            .map(|entry| entry.workspace().entity_id());
        if current != self.last_notified_active_session_workspace {
            self.last_notified_active_session_workspace = current;
            cx.emit(workspace::SidebarEvent::ActiveSessionChanged);
        }
    }

    fn schedule_new_project_session_check(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Self::in_agent_panel(cx) {
            return;
        }
        let workspace_id = workspace.entity_id();
        if self.prompted_new_project_workspaces.contains(&workspace_id) {
            return;
        }
        if workspace.read(cx).project_group_key(cx).is_empty()
            || workspace.read(cx).project().read(cx).is_via_collab()
        {
            return;
        }
        let is_active_now = self
            .multi_workspace
            .upgrade()
            .is_some_and(|mw| mw.read(cx).workspace() == workspace);
        if !is_active_now || workspace.read(cx).panel::<AgentPanel>(cx).is_none() {
            self.pending_new_project_session_checks.insert(workspace_id);
            return;
        }
        self.pending_new_project_session_checks.remove(&workspace_id);
        let group_key = workspace.read(cx).project_group_key(cx);
        let weak_workspace = workspace.downgrade();
        let multi_workspace = self.multi_workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (thread_reload, terminal_reload) = gpui::AsyncApp::update(cx, |cx| {
                let thread_reload = ThreadMetadataStore::try_global(cx)
                    .map(|store| store.read(cx).reload_task());
                let terminal_reload = TerminalThreadMetadataStore::try_global(cx)
                    .map(|store| store.read(cx).reload_task());
                (thread_reload, terminal_reload)
            });
            if let Some(task) = thread_reload {
                task.await;
            }
            if let Some(task) = terminal_reload {
                task.await;
            }
            let Some((workspace, is_active)) = gpui::AsyncApp::update(cx, |cx| {
                let workspace = weak_workspace.upgrade()?;
                let mw = multi_workspace.upgrade()?;
                Some((workspace.clone(), mw.read(cx).workspace() == &workspace))
            }) else {
                return;
            };
            if !is_active {
                let _ = this.update(cx, |this, _| {
                    if !this.prompted_new_project_workspaces.contains(&workspace_id) {
                        this.pending_new_project_session_checks.insert(workspace_id);
                    }
                });
                return;
            }
            let has_sessions = this
                .read_with(cx, |this, cx| {
                    this.project_group_has_non_empty_sessions(&group_key, cx)
                })
                .unwrap_or(true);
            let _ = this.update_in(cx, |this, window, cx| {
                if !Self::in_agent_panel(cx) {
                    return;
                }
                if this.prompted_new_project_workspaces.contains(&workspace_id) {
                    return;
                }
                if !this
                    .multi_workspace
                    .upgrade()
                    .is_some_and(|mw| mw.read(cx).workspace() == &workspace)
                {
                    this.pending_new_project_session_checks.insert(workspace_id);
                    return;
                }
                this.pending_new_project_session_checks.remove(&workspace_id);
                this.prompted_new_project_workspaces.insert(workspace_id);
                if has_sessions {
                    let already_showing_session = workspace
                        .read(cx)
                        .panel::<AgentPanel>(cx)
                        .is_some_and(|panel| {
                            let panel = panel.read(cx);
                            panel.active_terminal_id().is_some()
                                || panel.active_thread_id(cx).is_some_and(|tid| {
                                    ThreadMetadataStore::global(cx)
                                        .read(cx)
                                        .entry(tid)
                                        .is_some_and(|m| !m.archived && !m.is_draft())
                                })
                        });
                    if !already_showing_session {
                        this.activate_most_recent_session_in_group(&group_key, window, cx);
                    }
                } else {
                    workspace.update(cx, |workspace, cx| {
                        workspace.open_panel::<AgentPanel>(window, cx);
                        if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                            panel.update(cx, |panel, cx| {
                                panel.open_new_session_kind_picker(window, cx);
                            });
                        }
                    });
                }
            });
        })
        .detach();
    }

    fn project_group_has_non_empty_sessions(&self, group_key: &ProjectGroupKey, cx: &App) -> bool {
        self.project_group_has_non_empty_sessions_excluding(group_key, None, cx)
    }

    fn project_group_has_non_empty_sessions_excluding(
        &self,
        group_key: &ProjectGroupKey,
        exclude_terminal: Option<TerminalId>,
        cx: &App,
    ) -> bool {
        let host = group_key.host();
        let terminal_store = TerminalThreadMetadataStore::global(cx).read(cx);
        let thread_store = ThreadMetadataStore::global(cx).read(cx);
        let mw = self.multi_workspace.upgrade();
        let group_workspaces: Vec<Entity<Workspace>> = mw
            .as_ref()
            .map(|mw| {
                mw.read(cx)
                    .workspaces_for_project_group(group_key, cx)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let has_live_terminal = group_workspaces.iter().any(|ws| {
            ws.read(cx).panel::<AgentPanel>(cx).is_some_and(|panel| {
                panel
                    .read(cx)
                    .live_terminal_metadata(cx)
                    .iter()
                    .any(|m| Some(m.terminal_id) != exclude_terminal)
            })
        });
        if has_live_terminal {
            return true;
        }
        let terminal_counts = |metadata: &TerminalThreadMetadata| {
            Some(metadata.terminal_id) != exclude_terminal
        };
        if terminal_store
            .entries_for_main_worktree_path(group_key.path_list(), host)
            .chain(terminal_store.entries_for_path(group_key.path_list(), host))
            .any(terminal_counts)
        {
            return true;
        }
        for ws in &group_workspaces {
            let ws_paths = workspace_path_list(ws, cx);
            if !ws_paths.paths().is_empty()
                && terminal_store
                    .entries_for_path(&ws_paths, host)
                    .any(terminal_counts)
            {
                return true;
            }
        }
        let thread_counts = |metadata: &ThreadMetadata| !metadata.archived && !metadata.is_draft();
        if thread_store
            .entries_for_main_worktree_path(group_key.path_list(), host)
            .chain(thread_store.entries_for_path(group_key.path_list(), host))
            .any(thread_counts)
        {
            return true;
        }
        for ws in &group_workspaces {
            let ws_paths = workspace_path_list(ws, cx);
            if !ws_paths.paths().is_empty()
                && thread_store
                    .entries_for_path(&ws_paths, host)
                    .any(thread_counts)
            {
                return true;
            }
        }
        false
    }

    fn activate_most_recent_session_in_group(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = group_key.host();
        let group_workspaces: Vec<Entity<Workspace>> = self
            .multi_workspace
            .upgrade()
            .map(|mw| {
                mw.read(cx)
                    .workspaces_for_project_group(group_key, cx)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let extra_path_lists: Vec<PathList> = group_workspaces
            .iter()
            .map(|ws| workspace_path_list(ws, cx))
            .filter(|paths| !paths.paths().is_empty())
            .collect();

        let best_terminal = {
            let store = TerminalThreadMetadataStore::global(cx).read(cx);
            let mut best = store
                .entries_for_main_worktree_path(group_key.path_list(), host)
                .chain(store.entries_for_path(group_key.path_list(), host))
                .max_by_key(|m| m.created_at)
                .cloned();
            for ws_paths in &extra_path_lists {
                if let Some(candidate) = store
                    .entries_for_path(ws_paths, host)
                    .max_by_key(|m| m.created_at)
                {
                    if best
                        .as_ref()
                        .is_none_or(|b| candidate.created_at > b.created_at)
                    {
                        best = Some(candidate.clone());
                    }
                }
            }
            for ws in &group_workspaces {
                if let Some(panel) = ws.read(cx).panel::<AgentPanel>(cx) {
                    if let Some(candidate) = panel
                        .read(cx)
                        .live_terminal_metadata(cx)
                        .into_iter()
                        .max_by_key(|m| m.created_at)
                    {
                        if best
                            .as_ref()
                            .is_none_or(|b| candidate.created_at > b.created_at)
                        {
                            best = Some(candidate);
                        }
                    }
                }
            }
            best
        };
        let best_thread = {
            let store = ThreadMetadataStore::global(cx).read(cx);
            let mut best = store
                .entries_for_main_worktree_path(group_key.path_list(), host)
                .chain(store.entries_for_path(group_key.path_list(), host))
                .filter(|m| !m.archived && !m.is_draft())
                .max_by_key(|m| Self::thread_display_time(m))
                .cloned();
            for ws_paths in &extra_path_lists {
                if let Some(candidate) = store
                    .entries_for_path(ws_paths, host)
                    .filter(|m| !m.archived && !m.is_draft())
                    .max_by_key(|m| Self::thread_display_time(m))
                {
                    if best.as_ref().is_none_or(|b| {
                        Self::thread_display_time(candidate) > Self::thread_display_time(b)
                    }) {
                        best = Some(candidate.clone());
                    }
                }
            }
            best
        };
        let choose_terminal = match (&best_terminal, &best_thread) {
            (Some(term), Some(thread)) => term.created_at >= Self::thread_display_time(thread),
            (Some(_), None) => true,
            _ => false,
        };
        if choose_terminal && let Some(metadata) = best_terminal {
            let ws = self
                .workspace_for_thread_paths(metadata.folder_paths(), host, cx)
                .or_else(|| group_workspaces.first().cloned())
                .map(ThreadEntryWorkspace::Open)
                .unwrap_or_else(|| ThreadEntryWorkspace::Closed {
                    folder_paths: metadata.folder_paths().clone(),
                    project_group_key: group_key.clone(),
                });
            self.activate_terminal_entry(metadata, ws, false, window, cx);
        } else if let Some(metadata) = best_thread {
            if let Some(ws) = self
                .workspace_for_thread_paths(metadata.folder_paths(), host, cx)
                .or_else(|| group_workspaces.first().cloned())
            {
                self.activate_thread(metadata, &ws, false, None, window, cx);
            } else {
                let folder_paths = metadata.folder_paths().clone();
                self.open_workspace_and_activate_thread(
                    metadata,
                    folder_paths,
                    group_key,
                    None,
                    Vec::new(),
                    window,
                    cx,
                );
            }
        }
    }

    fn maybe_remove_empty_project_group_in_agent_panel(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.maybe_remove_empty_project_group_in_agent_panel_excluding(group_key, None, window, cx)
    }

    fn maybe_remove_empty_project_group_in_agent_panel_excluding(
        &mut self,
        group_key: &ProjectGroupKey,
        exclude_terminal: Option<TerminalId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !Self::in_agent_panel(cx) || group_key.is_empty() {
            return false;
        }
        if self.project_group_has_non_empty_sessions_excluding(group_key, exclude_terminal, cx) {
            return false;
        }
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        let group_key = group_key.clone();
        multi_workspace.update(cx, |mw, cx| {
            mw.remove_project_group(&group_key, window, cx)
                .detach_and_log_err(cx);
        });
        true
    }

    fn group_key_for_entry_workspace(
        &self,
        workspace: &ThreadEntryWorkspace,
        cx: &App,
    ) -> Option<ProjectGroupKey> {
        match workspace {
            ThreadEntryWorkspace::Open(ws) => {
                let key = ws.read(cx).project_group_key(cx);
                (!key.is_empty()).then_some(key)
            }
            ThreadEntryWorkspace::Closed {
                project_group_key, ..
            } => (!project_group_key.is_empty()).then(|| project_group_key.clone()),
        }
    }

    /// When switching workspaces, the active panel may still be showing
    /// a thread that was archived from a different workspace. In that
    /// case, create a fresh draft so the panel has valid content and
    /// `active_entry` can point at it.
    fn replace_archived_panel_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.active_workspace(cx) else {
            return;
        };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let Some(thread_id) = panel.read(cx).active_thread_id(cx) else {
            return;
        };
        let is_archived = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .is_some_and(|m| m.archived);
        if is_archived {
            self.create_new_thread(&workspace, window, cx);
        }
    }

    /// Syncs `active_entry` from the agent panel's current state.
    /// Called from `ActiveViewChanged` — the panel has settled into its
    /// new view, so we can safely read it without race conditions.
    ///
    /// Also resolves `pending_thread_activation` when the panel's
    /// active thread matches the pending activation.
    fn sync_active_entry_from_panel(&mut self, agent_panel: &Entity<AgentPanel>, cx: &App) -> bool {
        let Some(active_workspace) = self.active_workspace(cx) else {
            return false;
        };

        // Only sync when the event comes from the active workspace's panel.
        let is_active_panel = active_workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|p| p == *agent_panel);
        if !is_active_panel {
            return false;
        }

        let panel = agent_panel.read(cx);

        if let Some(pending_thread_id) = self.pending_thread_activation {
            let panel_thread_id = panel
                .active_conversation_view()
                .map(|cv| cv.read(cx).parent_id());

            if panel_thread_id == Some(pending_thread_id) {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: pending_thread_id,
                    session_id,
                    workspace: active_workspace,
                });
                self.pending_thread_activation = None;
                return true;
            }
            // Pending activation not yet resolved — keep current active_entry.
            return false;
        }

        if let Some(pending_terminal_id) = panel.pending_sidebar_terminal_selection() {
            if panel.active_terminal_id() == Some(pending_terminal_id) {
                self.active_entry = Some(ActiveEntry::Terminal {
                    terminal_id: pending_terminal_id,
                    workspace: active_workspace,
                });
                return true;
            }
            if matches!(
                self.active_entry,
                Some(ActiveEntry::Terminal { terminal_id, ref workspace })
                    if terminal_id == pending_terminal_id && *workspace == active_workspace
            ) {
                // Pending terminal spawn/attach not yet resolved — keep current active_entry.
                return false;
            }
        }

        if let Some(terminal_id) = panel.active_terminal_id() {
            self.active_entry = Some(ActiveEntry::Terminal {
                terminal_id,
                workspace: active_workspace,
            });
        } else if let Some(thread_id) = panel.active_thread_id(cx) {
            let is_archived = ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .is_some_and(|m| m.archived);
            if !is_archived {
                let session_id = panel
                    .active_agent_thread(cx)
                    .map(|thread| thread.read(cx).session_id().clone());
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id,
                    session_id,
                    workspace: active_workspace,
                });
            }
        }

        false
    }

    fn observe_docks(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        let docks: Vec<_> = workspace
            .read(cx)
            .all_docks()
            .into_iter()
            .cloned()
            .collect();
        let workspace = workspace.downgrade();
        for dock in docks {
            let workspace = workspace.clone();
            cx.observe(&dock, move |this, _dock, cx| {
                let Some(workspace) = workspace.upgrade() else {
                    return;
                };
                if !this.is_active_workspace(&workspace, cx) {
                    return;
                }

                cx.notify();
            })
            .detach();
        }
    }

    /// Opens a new workspace for a group that has no open workspaces.
    fn open_workspace_for_group(
        &mut self,
        project_group_key: &ProjectGroupKey,
        open_agent_panel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let path_list = project_group_key.path_list().clone();
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let Some(host) =
            self.restore_project_group_host_for_open(project_group_key, &active_workspace, cx)
        else {
            return;
        };
        let provisional_key = Some(project_group_key.clone());
        let mut connection_modal_id = None;

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| {
                    let (task, modal_id) = remote_connection::connect_with_modal_scoped(
                        &active_workspace,
                        options,
                        window,
                        cx,
                    );
                    connection_modal_id = modal_id;
                    task
                },
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |_this, cx| {
            let result = task.await;
            if let Some(modal_id) = connection_modal_id {
                remote_connection::dismiss_owned_connection_modal(&active_workspace, modal_id, cx);
            }
            let workspace = result?;
            if open_agent_panel {
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.open_panel::<AgentPanel>(window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_workspace_and_create_entry(
        &mut self,
        project_group_key: &ProjectGroupKey,
        target: NewEntryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let path_list = project_group_key.path_list().clone();
        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let Some(host) =
            self.restore_project_group_host_for_open(project_group_key, &active_workspace, cx)
        else {
            return;
        };
        let provisional_key = Some(project_group_key.clone());

        let task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                path_list,
                host,
                provisional_key,
                |options, window, cx| connect_remote(active_workspace, options, window, cx),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let workspace = task.await?;
            this.update_in(cx, |this, window, cx| match target {
                NewEntryTarget::LastCreatedKind => this.create_new_entry(&workspace, window, cx),
                NewEntryTarget::Terminal => this.create_new_terminal(&workspace, window, cx),
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Rebuilds the sidebar contents from current workspace and thread state.
    ///
    /// Iterates [`MultiWorkspace::project_group_keys`] to determine project
    /// groups, then populates thread entries from the metadata store and
    /// merges live thread info from active agent panels.
    ///
    /// Aim for a single forward pass over workspaces and threads plus an
    /// O(T log T) sort. Avoid adding extra scans over the data.
    ///
    /// Properties:
    ///
    /// - Should always show every workspace in the multiworkspace
    ///     - If you have no threads, and two workspaces for the worktree and the main workspace, make sure at least one is shown
    /// - Should always show every thread, associated with each workspace in the multiworkspace
    /// - After every build_contents, our "active" state should exactly match the current workspace's, current agent panel's current thread.
    fn rebuild_contents(&mut self, cx: &App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let mw = multi_workspace.read(cx);
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        let active_workspace = Some(mw.workspace().clone());

        let agent_server_store = workspaces
            .first()
            .map(|ws| ws.read(cx).project().read(cx).agent_server_store().clone());

        let query = if Self::in_agent_panel(cx) {
            String::new()
        } else {
            self.filter_editor.read(cx).text(cx)
        };

        let previous = mem::take(&mut self.contents);

        let old_statuses = &self.live_thread_statuses;

        let mut entries = Vec::new();
        let mut notified_threads = previous.notified_threads;
        let mut notified_terminals: HashSet<TerminalId> = HashSet::new();
        let mut new_live_statuses: HashMap<acp::SessionId, (AgentThreadStatus, ThreadId)> =
            HashMap::new();
        let mut current_session_ids: HashSet<acp::SessionId> = HashSet::new();
        let mut current_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut current_terminal_ids: HashSet<TerminalId> = HashSet::new();
        let mut project_header_indices: Vec<usize> = Vec::new();
        let mut seen_thread_ids: HashSet<agent_ui::ThreadId> = HashSet::new();
        let mut seen_terminal_ids: HashSet<TerminalId> = HashSet::new();

        let groups = mw.project_groups(cx);
        let terminal_group_hosts = groups
            .iter()
            .map(|group| {
                if group.workspaces.is_empty() {
                    restore_project_group_host(&group.key, cx)
                } else {
                    Ok(group.key.host().cloned())
                }
            })
            .collect::<Vec<_>>();
        // Saved groups must remain reachable even without a live workspace.
        let has_open_projects = groups.iter().any(|group| !group.key.is_empty())
            || workspaces
                .iter()
                .any(|ws| !ws.read(cx).project_group_key(cx).is_empty());

        let resolve_agent_icon = |agent_id: &AgentId| -> (IconName, Option<SharedString>) {
            let agent = Agent::from(agent_id.clone());
            let icon = match agent {
                Agent::NativeAgent => IconName::ZedAgent,
                Agent::Custom { .. } => IconName::Terminal,

                _ => IconName::ZedAgent,
            };
            let icon_from_external_svg = agent_server_store
                .as_ref()
                .and_then(|store| store.read(cx).agent_icon(&agent_id));
            (icon, icon_from_external_svg)
        };

        let mut live_notified_terminal_ids: HashSet<TerminalId> = HashSet::new();
        for workspace in &workspaces {
            if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                live_notified_terminal_ids.extend(
                    agent_panel
                        .read(cx)
                        .terminals(cx)
                        .into_iter()
                        .filter_map(|terminal| terminal.has_notification.then_some(terminal.id)),
                );
            }
        }

        let mut all_paths: Vec<PathBuf> = groups
            .iter()
            .flat_map(|group| group.key.path_list().paths().iter().cloned())
            .collect();
        all_paths.sort_unstable();
        all_paths.dedup();
        let path_details =
            util::disambiguate::compute_disambiguation_details(&all_paths, |path, detail| {
                project::path_suffix(path, detail)
            });
        let path_detail_map: HashMap<PathBuf, usize> =
            all_paths.into_iter().zip(path_details).collect();

        let mut branch_by_path: HashMap<PathBuf, SharedString> = HashMap::new();
        for ws in &workspaces {
            let project = ws.read(cx).project().read(cx);
            for repo in project.repositories(cx).values() {
                let snapshot = repo.read(cx).snapshot();
                if let Some(branch) = &snapshot.branch {
                    branch_by_path.insert(
                        snapshot.work_directory_abs_path.to_path_buf(),
                        SharedString::from(Arc::<str>::from(branch.name())),
                    );
                }
                for linked_wt in snapshot.linked_worktrees() {
                    if let Some(branch) = linked_wt.branch_name() {
                        branch_by_path.insert(
                            linked_wt.path.clone(),
                            SharedString::from(Arc::<str>::from(branch)),
                        );
                    }
                }
            }
        }

        for (group, terminal_group_host) in groups.iter().zip(&terminal_group_hosts) {
            let group_key = &group.key;
            let group_workspaces = &group.workspaces;
            let group_host = group_key.host();
            let mut workspace_by_path_list = HashMap::new();
            let mut local_workspace_by_path_list = group_host.is_none().then(HashMap::new);
            for workspace in group_workspaces {
                let path_list = workspace_path_list(workspace, cx);
                if let Some(local_workspaces) = &mut local_workspace_by_path_list
                    && workspace.read(cx).project().read(cx).is_local()
                {
                    local_workspaces.insert(path_list.clone(), workspace);
                }
                workspace_by_path_list.insert(path_list, workspace);
            }
            let thread_workspace_by_path_list = local_workspace_by_path_list
                .as_ref()
                .unwrap_or(&workspace_by_path_list);
            let resolve_workspace = |folder_paths: &PathList,
                                     workspaces: &HashMap<PathList, &Entity<Workspace>>|
             -> ThreadEntryWorkspace {
                workspaces
                    .get(folder_paths)
                    .map(|ws| ThreadEntryWorkspace::Open((*ws).clone()))
                    .unwrap_or_else(|| ThreadEntryWorkspace::Closed {
                        folder_paths: folder_paths.clone(),
                        project_group_key: group_key.clone(),
                    })
            };
            let linked_worktree_path_lists =
                linked_worktree_path_lists_for_workspaces(group_workspaces, cx);
            let make_terminal_entry =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    let worktrees =
                        worktree_info_from_thread_paths(&metadata.worktree_paths, &branch_by_path);
                    let has_notification =
                        live_notified_terminal_ids.contains(&metadata.terminal_id);
                    TerminalEntry {
                        metadata,
                        workspace,
                        worktrees,
                        has_notification,
                        highlight_positions: Vec::new(),
                    }
                };

            let mut terminals = Vec::new();
            let terminal_store = TerminalThreadMetadataStore::global(cx);
            let mut push_terminal_metadata =
                |metadata: TerminalThreadMetadata, workspace: ThreadEntryWorkspace| {
                    if !seen_terminal_ids.insert(metadata.terminal_id) {
                        return;
                    }
                    terminals.push(make_terminal_entry(metadata, workspace));
                };
            if let Ok(host) = terminal_group_host {
                let terminal_store = terminal_store.read(cx);
                for row in terminal_store
                    .entries_for_main_worktree_path(group_key.path_list(), host.as_ref())
                    .chain(terminal_store.entries_for_path(group_key.path_list(), host.as_ref()))
                    .cloned()
                {
                    let workspace = resolve_workspace(row.folder_paths(), &workspace_by_path_list);
                    push_terminal_metadata(row, workspace);
                }
                for ws in group_workspaces {
                    let ws_paths = workspace_path_list(ws, cx);
                    if ws_paths.paths().is_empty() {
                        continue;
                    }
                    for row in terminal_store
                        .entries_for_path(&ws_paths, host.as_ref())
                        .cloned()
                    {
                        push_terminal_metadata(row, ThreadEntryWorkspace::Open(ws.clone()));
                    }
                }
                for linked_paths in &linked_worktree_path_lists {
                    for row in terminal_store
                        .entries_for_path(linked_paths, host.as_ref())
                        .cloned()
                    {
                        let workspace = ThreadEntryWorkspace::Closed {
                            folder_paths: linked_paths.clone(),
                            project_group_key: group_key.clone(),
                        };
                        push_terminal_metadata(row, workspace);
                    }
                }
            }
            if let Some(RemoteConnectionOptions::Ssh(group_host)) = group_key.host()
                && group_workspaces.is_empty()
                && group_host.args.is_none()
                && group_host.port_forwards.is_none()
            {
                // A sanitized heading can display a record with a different or
                // unknown saved route. The heading does not prove that route.
                for row in terminal_store.read(cx).entries() {
                    let matches_heading = |key: &ProjectGroupKey| {
                        key.host().map(|host| host.identity())
                            == row.remote_connection.as_ref().map(|host| host.identity())
                            && (key.path_list() == row.main_worktree_paths()
                                || key.path_list() == row.folder_paths())
                    };
                    if !matches_heading(group_key)
                        || groups
                            .iter()
                            .zip(&terminal_group_hosts)
                            .any(|(group, host)| {
                                matches_heading(&group.key)
                                    && host.as_ref().is_ok_and(|host| {
                                        same_terminal_remote_connection(
                                            host.as_ref(),
                                            row.remote_connection.as_ref(),
                                        )
                                    })
                            })
                        || groups
                            .iter()
                            .filter(|group| matches_heading(&group.key))
                            .count()
                            != 1
                    {
                        continue;
                    }
                    push_terminal_metadata(
                        row.clone(),
                        ThreadEntryWorkspace::Closed {
                            folder_paths: row.folder_paths().clone(),
                            project_group_key: group_key.clone(),
                        },
                    );
                }
            }
            for workspace in group_workspaces {
                let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
                    continue;
                };
                let live_metadata = agent_panel.read(cx).live_terminal_metadata(cx);
                for metadata in live_metadata {
                    push_terminal_metadata(metadata, ThreadEntryWorkspace::Open(workspace.clone()));
                }
            }
            current_terminal_ids.extend(
                terminals
                    .iter()
                    .map(|terminal| terminal.metadata.terminal_id),
            );
            notified_terminals.extend(terminals.iter().filter_map(|terminal| {
                terminal
                    .has_notification
                    .then_some(terminal.metadata.terminal_id)
            }));
            if group_key.is_empty() {
                continue;
            }

            let label = group_key.display_name(&path_detail_map);

            let is_collapsed = self.is_group_collapsed(group_key, cx);
            let should_load_threads = !is_collapsed || !query.is_empty();

            let is_active = active_workspace
                .as_ref()
                .is_some_and(|active| group_workspaces.contains(active));

            // Collect live thread infos from all workspaces in this group.
            let live_infos = group_workspaces
                .iter()
                .flat_map(|ws| all_thread_infos_for_workspace(ws, cx));

            let mut threads: Vec<Arc<ThreadEntry>> = Vec::new();
            let mut has_running_threads = false;
            let mut waiting_thread_count: usize = 0;

            if should_load_threads {
                let thread_store = ThreadMetadataStore::global(cx);

                let make_thread_entry =
                    |row: ThreadMetadata, workspace: ThreadEntryWorkspace| -> Arc<ThreadEntry> {
                        let (icon, icon_from_external_svg) = resolve_agent_icon(&row.agent_id);
                        let worktrees =
                            worktree_info_from_thread_paths(&row.worktree_paths, &branch_by_path);
                        // Start drafts as `WithContent`; the post-processing
                        // pass below downgrades them to `Empty` if no draft
                        // label can be derived.
                        let draft = row.is_draft().then_some(DraftKind::WithContent);
                        Arc::new(ThreadEntry {
                            metadata: row,
                            icon,
                            icon_from_external_svg,
                            status: AgentThreadStatus::default(),
                            workspace,
                            is_live: false,
                            is_background: false,
                            is_title_generating: false,
                            draft,
                            highlight_positions: Vec::new(),
                            worktrees,
                            diff_stats: DiffStats::default(),
                        })
                    };

                // Main code path: one query per group via main_worktree_paths.
                // The main_worktree_paths column is set on all new threads and
                // points to the group's canonical paths regardless of which
                // linked worktree the thread was opened in.
                for row in thread_store
                    .read(cx)
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace =
                        resolve_workspace(row.folder_paths(), thread_workspace_by_path_list);
                    threads.push(make_thread_entry(row, workspace));
                }

                // Legacy threads did not have `main_worktree_paths` populated, so they
                // must be queried by their `folder_paths`.

                // Load any legacy threads for the main worktrees of this project group.
                for row in thread_store
                    .read(cx)
                    .entries_for_path(group_key.path_list(), group_host)
                    .cloned()
                {
                    if !seen_thread_ids.insert(row.thread_id) {
                        continue;
                    }
                    let workspace =
                        resolve_workspace(row.folder_paths(), thread_workspace_by_path_list);
                    threads.push(make_thread_entry(row, workspace));
                }

                // Also surface any thread whose `folder_paths` equals
                // one of this group's open workspaces' root paths.
                // The three lookups above can all miss when the
                // thread's stored `main_worktree_paths` disagree with
                // the group key (for example, a stale row whose main
                // paths equal its folder paths for a linked-worktree
                // workspace). The thread will be rewritten into the
                // correct shape the next time `handle_conversation_event`
                // fires, but until then the sidebar should still show
                // it under the group whose workspace it actually
                // belongs to.
                for ws in group_workspaces {
                    if group_host.is_none() && !ws.read(cx).project().read(cx).is_local() {
                        continue;
                    }
                    let ws_paths = workspace_path_list(ws, cx);
                    if ws_paths.paths().is_empty() {
                        continue;
                    }
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(&ws_paths, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Open(ws.clone()),
                        ));
                    }
                }

                // Load any legacy threads for any single linked worktree of this project group.
                for worktree_path_list in &linked_worktree_path_lists {
                    for row in thread_store
                        .read(cx)
                        .entries_for_path(worktree_path_list, group_host)
                        .cloned()
                    {
                        if !seen_thread_ids.insert(row.thread_id) {
                            continue;
                        }
                        threads.push(make_thread_entry(
                            row,
                            ThreadEntryWorkspace::Closed {
                                folder_paths: worktree_path_list.clone(),
                                project_group_key: group_key.clone(),
                            },
                        ));
                    }
                }

                for thread in &mut threads {
                    if thread.draft.is_none() {
                        continue;
                    }
                    if let Some((label, kind)) = draft_display_label_for_thread_metadata(
                        &thread.metadata,
                        &thread.workspace,
                        cx,
                    ) {
                        let thread = Arc::make_mut(thread);
                        thread.metadata.title = Some(label);
                        thread.draft = Some(kind);
                    }
                }
                threads.retain(|thread| thread.draft.is_none() || thread.metadata.title.is_some());

                // Keep empty drafts only while their thread is active; preserve
                // drafts with content because they hold user-typed state.
                let in_agent_panel = Self::in_agent_panel(cx);
                let pending_activation = self.pending_thread_activation;
                let active_panel_thread_id = active_workspace
                    .as_ref()
                    .and_then(|ws| ws.read(cx).panel::<AgentPanel>(cx))
                    .and_then(|panel| panel.read(cx).active_thread_id(cx));
                threads.retain(|thread| {
                    if thread.draft != Some(DraftKind::Empty) {
                        return true;
                    }
                    if in_agent_panel {
                        if let Some(pending_id) = pending_activation {
                            pending_id == thread.metadata.thread_id
                        } else {
                            Some(thread.metadata.thread_id) == active_panel_thread_id
                        }
                    } else {
                        if pending_activation.is_some() {
                            return false;
                        }
                        Some(thread.metadata.thread_id) == active_panel_thread_id
                    }
                });

                // Build a lookup from live_infos and compute running/waiting
                // counts in a single pass.
                let mut live_info_by_session: HashMap<acp::SessionId, ActiveThreadInfo> =
                    HashMap::new();
                for info in live_infos {
                    if info.status == AgentThreadStatus::Running {
                        has_running_threads = true;
                    }
                    if info.status == AgentThreadStatus::WaitingForConfirmation {
                        waiting_thread_count += 1;
                    }
                    live_info_by_session.insert(info.session_id.clone(), info);
                }

                // Merge live info into threads and update notification state
                // in a single pass.
                for thread in &mut threads {
                    if let Some(session_id) = thread.metadata.session_id.clone() {
                        if let Some(info) = live_info_by_session.get(&session_id) {
                            let status = info.status;
                            let thread_id = thread.metadata.thread_id;
                            Arc::make_mut(thread).apply_active_info(info);
                            new_live_statuses.insert(session_id, (status, thread_id));
                        }
                    }

                    let session_id = &thread.metadata.session_id;
                    let is_active_thread = self.active_entry.as_ref().is_some_and(|entry| {
                        entry.is_active_thread(&thread.metadata.thread_id)
                            && active_workspace
                                .as_ref()
                                .is_some_and(|active| active == entry.workspace())
                    });

                    if thread.status == AgentThreadStatus::Completed
                        && !is_active_thread
                        && session_id
                            .as_ref()
                            .and_then(|sid| old_statuses.get(sid))
                            .is_some_and(|(s, _)| *s == AgentThreadStatus::Running)
                    {
                        notified_threads.insert(thread.metadata.thread_id);
                    }

                    if is_active_thread && !thread.is_background {
                        notified_threads.remove(&thread.metadata.thread_id);
                    }
                }

                threads.sort_by(|a, b| {
                    let a_time = Self::thread_display_time(&a.metadata);
                    let b_time = Self::thread_display_time(&b.metadata);
                    b_time.cmp(&a_time)
                });
            } else {
                for info in live_infos {
                    if info.status == AgentThreadStatus::Running {
                        has_running_threads = true;
                    }
                    if info.status == AgentThreadStatus::WaitingForConfirmation {
                        waiting_thread_count += 1;
                    }
                    // Resolve the thread_id for this session so we can
                    // track its status and detect transitions even while
                    // the group is collapsed.
                    let thread_id = old_statuses
                        .get(&info.session_id)
                        .map(|(_, tid)| *tid)
                        .or_else(|| {
                            ThreadMetadataStore::global(cx)
                                .read(cx)
                                .entry_by_session(&info.session_id)
                                .map(|m| m.thread_id)
                        });

                    if let Some(thread_id) = thread_id {
                        let old_status = old_statuses.get(&info.session_id).map(|(s, _)| *s);
                        new_live_statuses.insert(info.session_id.clone(), (info.status, thread_id));
                        if info.status == AgentThreadStatus::Completed
                            && old_status == Some(AgentThreadStatus::Running)
                        {
                            notified_threads.insert(thread_id);
                        }
                    }
                }

                if is_active
                    && let Some(ActiveEntry::Thread { thread_id, .. }) = self.active_entry.as_ref()
                {
                    notified_threads.remove(thread_id);
                }
            }

            let has_visible_rows = !threads.is_empty() || !terminals.is_empty();
            let has_stored_thread_rows = !should_load_threads && !has_visible_rows && {
                let store = ThreadMetadataStore::global(cx).read(cx);
                store
                    .entries_for_main_worktree_path(group_key.path_list(), group_host)
                    .any(|metadata| {
                        let workspace = resolve_workspace(
                            metadata.folder_paths(),
                            thread_workspace_by_path_list,
                        );
                        thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                    })
                    || store
                        .entries_for_path(group_key.path_list(), group_host)
                        .any(|metadata| {
                            let workspace = resolve_workspace(
                                metadata.folder_paths(),
                                thread_workspace_by_path_list,
                            );
                            thread_metadata_would_render_sidebar_row(metadata, &workspace, cx)
                        })
            };
            let has_threads = has_visible_rows || has_stored_thread_rows;

            if !query.is_empty() {
                let workspace_highlight_positions =
                    fuzzy_match_positions(&query, &label).unwrap_or_default();
                let workspace_matched = !workspace_highlight_positions.is_empty();

                let mut matched_threads: Vec<Arc<ThreadEntry>> = Vec::new();
                for mut thread in threads {
                    let mut worktree_matched = false;
                    {
                        let thread = Arc::make_mut(&mut thread);
                        let title = thread.metadata.display_title();
                        if let Some(positions) = fuzzy_match_positions(&query, title.as_ref()) {
                            thread.highlight_positions = positions;
                        }
                        for worktree in &mut thread.worktrees {
                            let Some(name) = worktree.worktree_name.as_ref() else {
                                continue;
                            };
                            if let Some(positions) = fuzzy_match_positions(&query, name) {
                                worktree.highlight_positions = positions;
                                worktree_matched = true;
                            }
                        }
                    }
                    if workspace_matched
                        || !thread.highlight_positions.is_empty()
                        || worktree_matched
                    {
                        matched_threads.push(thread);
                    }
                }

                let mut matched_terminals: Vec<TerminalEntry> = Vec::new();
                for mut terminal in terminals {
                    let mut terminal_matched = false;
                    let terminal_title = terminal.metadata.display_title();
                    if let Some(positions) = fuzzy_match_positions(&query, terminal_title.as_ref())
                    {
                        terminal.highlight_positions = positions;
                        terminal_matched = true;
                    }
                    let mut worktree_matched = false;
                    for worktree in &mut terminal.worktrees {
                        let Some(name) = worktree.worktree_name.as_ref() else {
                            continue;
                        };
                        if let Some(positions) = fuzzy_match_positions(&query, name) {
                            worktree.highlight_positions = positions;
                            worktree_matched = true;
                        }
                    }
                    if workspace_matched || terminal_matched || worktree_matched {
                        matched_terminals.push(terminal);
                    }
                }

                if matched_threads.is_empty() && matched_terminals.is_empty() && !workspace_matched
                {
                    continue;
                }

                // Check for notifications: threads that completed while not active.
                let has_thread_notifications = matched_threads
                    .iter()
                    .any(|t| notified_threads.contains(&t.metadata.thread_id));
                let has_terminal_notifications = matched_terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: workspace_highlight_positions,
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                Self::push_entries_by_display_time(
                    &mut entries,
                    matched_terminals,
                    matched_threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            } else {
                let has_terminal_notifications = terminals
                    .iter()
                    .any(|t| notified_terminals.contains(&t.metadata.terminal_id));

                // When collapsed, threads aren't loaded into `threads`, so we
                // query the store for thread IDs to check notifications and
                // to prevent the retain below from purging them.
                let has_thread_notifications = if threads.is_empty() && !notified_threads.is_empty()
                {
                    let thread_store = ThreadMetadataStore::global(cx);
                    let store = thread_store.read(cx);
                    let group_thread_ids = store
                        .entries_for_main_worktree_path(group_key.path_list(), group_host)
                        .chain(store.entries_for_path(group_key.path_list(), group_host))
                        .map(|m| m.thread_id)
                        .collect::<HashSet<_>>();
                    current_thread_ids.extend(group_thread_ids.iter());
                    group_thread_ids
                        .iter()
                        .any(|id| notified_threads.contains(id))
                } else {
                    threads
                        .iter()
                        .any(|t| notified_threads.contains(&t.metadata.thread_id))
                };

                project_header_indices.push(entries.len());
                entries.push(ListEntry::ProjectHeader {
                    key: group_key.clone(),
                    label,
                    highlight_positions: Vec::new(),
                    has_running_threads,
                    waiting_thread_count,
                    has_notifications: has_thread_notifications || has_terminal_notifications,
                    is_active,
                    has_threads,
                });

                if is_collapsed {
                    continue;
                }

                Self::push_entries_by_display_time(
                    &mut entries,
                    terminals,
                    threads,
                    &mut current_session_ids,
                    &mut current_thread_ids,
                );
            }
        }

        notified_threads.retain(|id| current_thread_ids.contains(id));

        self.thread_last_accessed
            .retain(|id, _| current_thread_ids.contains(id));
        self.terminal_last_accessed
            .retain(|id, _| current_terminal_ids.contains(id));

        self.live_thread_statuses = new_live_statuses;

        self.contents = SidebarContents {
            entries,
            notified_threads,
            notified_terminals,
            project_header_indices,
            has_open_projects,
        };
    }

    fn schedule_update_entries(&mut self, select_first_after_update: bool, cx: &mut Context<Self>) {
        if self.update_task.is_some() && !select_first_after_update {
            return;
        }

        self.update_task = Some(cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.update_task = None;
                this.update_entries(cx);
                if select_first_after_update {
                    this.select_first_entry();
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    /// Rebuilds the sidebar's visible entries from already-cached state.
    fn update_entries(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        if !multi_workspace.read(cx).multi_workspace_enabled(cx) {
            return;
        }

        self.move_saved_entries_of_open_checkouts(&multi_workspace, cx);
        regroup_unused_legacy_delta_project_groups(&multi_workspace, cx);

        let had_notifications = self.has_notifications(cx);
        let previous_shapes: Vec<EntryShape> =
            self.entry_shapes(multi_workspace.read(cx)).collect();

        if Self::in_agent_panel(cx) {
            multi_workspace.update(cx, |multi_workspace, cx| {
                if multi_workspace.active_workspace_has_project(cx) {
                    multi_workspace.retain_active_workspace(cx);
                }
            });
        }

        if Self::in_agent_panel(cx) && self.active_entry.is_none() {
            self.sync_active_entry_from_active_workspace(cx);
        }

        self.rebuild_contents(cx);
        self.refresh_refilled_draft_times(cx);
        self.refresh_draft_editor_observations(cx);

        // Preserve measurements for unchanged entries so sticky headers do not flicker.
        self.apply_list_state_diff(&previous_shapes, multi_workspace.read(cx));

        self.prefetch_worktree_default_branches(cx);

        if had_notifications != self.has_notifications(cx) {
            multi_workspace.update(cx, |_, cx| {
                cx.notify();
            });
        }

        self.notify_if_active_session_workspace_changed(cx);
        cx.notify();
    }

    /// Splices only the changed entry range, leaving unchanged item measurements intact.
    fn apply_list_state_diff(
        &self,
        previous_shapes: &[EntryShape],
        multi_workspace: &MultiWorkspace,
    ) {
        let mut new_iter = self.entry_shapes(multi_workspace);
        let mut prefix_len = 0;
        let leading_new = loop {
            match (previous_shapes.get(prefix_len), new_iter.next()) {
                (Some(prev), Some(next)) if *prev == next => prefix_len += 1,
                (None, None) => return,
                (_, leading) => break leading,
            }
        };

        let new_tail: Vec<EntryShape> = leading_new.into_iter().chain(new_iter).collect();
        let prev_tail = &previous_shapes[prefix_len..];
        let suffix_len = prev_tail
            .iter()
            .rev()
            .zip(new_tail.iter().rev())
            .take_while(|(prev, next)| prev == next)
            .count();

        let old_changed = prefix_len..previous_shapes.len() - suffix_len;
        let new_changed_count = new_tail.len() - suffix_len;
        self.list_state.splice(old_changed, new_changed_count);
    }

    fn entry_shapes<'a>(
        &'a self,
        multi_workspace: &'a MultiWorkspace,
    ) -> impl Iterator<Item = EntryShape> + 'a {
        self.contents.entries.iter().map(move |entry| match entry {
            ListEntry::ProjectHeader {
                key, has_threads, ..
            } => EntryShape::ProjectHeader {
                key: key.clone(),
                has_threads: *has_threads,
                is_collapsed: multi_workspace
                    .group_state_by_key(key)
                    .map(|state| !state.expanded)
                    .unwrap_or(false),
            },
            ListEntry::Thread(thread) => EntryShape::Thread(thread.metadata.thread_id),
            ListEntry::Terminal(terminal) => EntryShape::Terminal(terminal.metadata.terminal_id),
        })
    }

    /// Detects drafts that just went from empty back to having content and
    /// refreshes their interaction time to now, so a re-filled draft sorts to
    /// the top of the list instead of falling back to its original creation time.
    fn refresh_refilled_draft_times(&mut self, cx: &mut Context<Self>) {
        let mut new_kinds: HashMap<ThreadId, DraftKind> = HashMap::new();
        let mut refilled: Vec<ThreadId> = Vec::new();

        for entry in &self.contents.entries {
            let ListEntry::Thread(thread) = entry else {
                continue;
            };
            let Some(kind) = thread.draft else {
                continue;
            };
            let thread_id = thread.metadata.thread_id;

            if kind == DraftKind::WithContent
                && self.draft_kinds.get(&thread_id) == Some(&DraftKind::Empty)
            {
                refilled.push(thread_id);
            }
            new_kinds.insert(thread_id, kind);
        }
        self.draft_kinds = new_kinds;

        if refilled.is_empty() {
            return;
        }

        let now = Utc::now();

        ThreadMetadataStore::global(cx).update(cx, |store, store_cx| {
            for thread_id in refilled {
                store.update_interacted_at(&thread_id, now, store_cx);
            }
        });
    }

    /// Re-establishes subscriptions to each visible draft's message editor
    /// so we rebuild entries (and their displayed titles) as the user types.
    fn refresh_draft_editor_observations(&mut self, cx: &mut Context<Self>) {
        self._draft_editor_observations.clear();
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let draft_conversation_views: Vec<Entity<agent_ui::ConversationView>> = multi_workspace
            .read(cx)
            .workspaces()
            .filter_map(|ws| ws.read(cx).panel::<AgentPanel>(cx))
            .flat_map(|panel| panel.read(cx).conversation_views())
            .collect();

        for cv in draft_conversation_views {
            if let Some(thread_view) = cv.read(cx).active_thread() {
                let editor = thread_view.read(cx).message_editor.clone();
                self._draft_editor_observations.push(cx.subscribe(
                    &editor,
                    |this, _editor, event, cx| match event {
                        MessageEditorEvent::Edited => this.schedule_update_entries(false, cx),
                        _ => (),
                    },
                ));
            }
            // Also subscribe to the ConversationView itself so that editor
            // replacements during lifecycle transitions (Loading →
            // Connected) re-wire the editor observation above.
            self._draft_editor_observations.push(cx.subscribe(
                &cv,
                |this, _cv, _event: &StateChange, cx| {
                    this.schedule_update_entries(false, cx);
                },
            ));
        }
    }

    fn select_first_entry(&mut self) {
        self.selection = self
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Thread(_) | ListEntry::Terminal(_)))
            .or_else(|| {
                if self.contents.entries.is_empty() {
                    None
                } else {
                    Some(0)
                }
            });
    }

    fn render_list_entry(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.contents.entries.get(ix) else {
            return div().into_any_element();
        };
        let is_focused = self.focus_handle.is_focused(window);
        // is_selected means the keyboard selector is here.
        let is_selected = is_focused && self.selection == Some(ix);

        let is_group_header_after_first =
            ix > 0 && matches!(entry, ListEntry::ProjectHeader { .. });

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|active| active.matches_entry(entry));

        let rendered = match entry {
            ListEntry::ProjectHeader {
                key,
                label,
                highlight_positions,
                has_running_threads,
                waiting_thread_count,
                has_notifications,
                is_active: is_active_group,
                has_threads,
            } => {
                self.project_header_menu_handles.entry(ix).or_default();
                self.project_header_new_thread_menu_handles
                    .entry(ix)
                    .or_default();

                self.render_project_header(
                    ix,
                    false,
                    key,
                    label,
                    highlight_positions,
                    *has_running_threads,
                    *waiting_thread_count,
                    *has_notifications,
                    *is_active_group,
                    is_selected,
                    *has_threads,
                    // has_active_draft,
                    cx,
                )
            }
            ListEntry::Thread(thread) => self.render_thread(ix, thread, is_active, is_selected, cx),
            ListEntry::Terminal(terminal) => {
                self.render_terminal(ix, terminal, is_active, is_selected, cx)
            }
        };

        if is_group_header_after_first {
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(rendered)
                .into_any_element()
        } else {
            rendered
        }
    }

    fn render_remote_project_icon(
        &self,
        ix: usize,
        host: Option<&RemoteConnectionOptions>,
    ) -> Option<AnyElement> {
        let remote_icon_per_type = match host? {
            RemoteConnectionOptions::Wsl(_) => IconName::Linux,
            RemoteConnectionOptions::Docker(_) => IconName::Box,
            _ => IconName::Server,
        };

        Some(
            div()
                .id(format!("remote-project-icon-{}", ix))
                .child(
                    Icon::new(remote_icon_per_type)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                )
                .tooltip(Tooltip::text("Remote Project"))
                .into_any_element(),
        )
    }

    fn render_project_header(
        &self,
        ix: usize,
        is_sticky: bool,
        key: &ProjectGroupKey,
        label: &SharedString,
        highlight_positions: &[usize],
        has_running_threads: bool,
        waiting_thread_count: usize,
        has_notifications: bool,
        is_active: bool,
        is_focused: bool,
        has_threads: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = key.host();

        let has_filter = self.has_filter_query(cx);

        let id_prefix = if is_sticky { "sticky-" } else { "" };
        let id = SharedString::from(format!("{id_prefix}project-header-{ix}"));
        let group_name = SharedString::from(format!("{id_prefix}header-group-{ix}"));

        let is_collapsed = self.is_group_collapsed(key, cx);
        let disclosure_icon = if is_collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        let key_for_toggle = key.clone();
        let key_for_focus = key.clone();

        let color = cx.theme().colors();
        let sidebar_base_bg = if is_sticky {
            color.panel_background_for_overlay()
        } else {
            color.panel_background
        };

        // The fade gradient renders as a visible patch on transparent windows,
        // so truncate the label instead.
        let opaque_window = cx.theme().window_background_appearance()
            == WindowBackgroundAppearance::Opaque
            && sidebar_base_bg.a >= 1.0;

        let label = if highlight_positions.is_empty() {
            Label::new(label.clone())
                .when(!is_active, |this| this.color(Color::Muted))
                .when(!opaque_window, |this| this.truncate())
                .into_any_element()
        } else {
            HighlightedLabel::new(label.clone(), highlight_positions.to_vec())
                .when(!is_active, |this| this.color(Color::Muted))
                .when(!opaque_window, |this| this.truncate())
                .into_any_element()
        };

        let base_bg = color.background.blend(sidebar_base_bg);

        let hover_solid = base_bg.blend(color.ghost_element_hover);
        let active_solid = base_bg.blend(color.ghost_element_active);

        let group_name_for_gradient = group_name.clone();
        let gradient_overlay = move || {
            GradientFade::new(base_bg, hover_solid, active_solid)
                .width(px(92.0))
                .right(px(-2.0))
                .gradient_stop(0.7)
                .when(!has_filter, |this| {
                    this.group_name(group_name_for_gradient.clone())
                })
        };

        let header = h_flex()
            .id(id)
            .group(&group_name)
            .when(!has_filter, |this| this.cursor_pointer())
            .relative()
            // Every header but the first also gets 1px from its separator wrapper (or the sticky
            // copy's bottom border), so only the first one has to supply the full tab height.
            .h(if Self::is_compact(cx) && !is_sticky && ix == 0 {
                Tab::container_height(cx)
            } else {
                Tab::content_height(cx)
            })
            .w_full()
            .pl_2()
            .pr_1p5()
            .justify_between()
            .border_1()
            .border_r_2()
            .map(|this| {
                if is_focused {
                    this.border_color(color.panel_focused_border)
                } else {
                    this.border_color(gpui::transparent_black())
                }
            })
            .when(!has_filter, |this| {
                this.hover(|s| s.bg(color.ghost_element_hover))
                    .group_active(&group_name, |s| s.bg(color.ghost_element_active))
            })
            .child(
                h_flex()
                    .relative()
                    .min_w_0()
                    .w_full()
                    .gap_1()
                    .child(label)
                    .when_some(self.render_remote_project_icon(ix, host), |this, icon| {
                        this.child(icon)
                    })
                    .when(is_collapsed, |this| {
                        this.when(has_running_threads, |this| {
                            this.child(
                                Icon::new(IconName::LoadCircle)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted)
                                    .with_rotate_animation(2),
                            )
                        })
                        .when(waiting_thread_count > 0, |this| {
                            let tooltip_text = if waiting_thread_count == 1 {
                                "1 thread is waiting for confirmation".to_string()
                            } else {
                                format!(
                                    "{waiting_thread_count} threads are waiting for confirmation",
                                )
                            };
                            this.child(
                                div()
                                    .id(format!("{id_prefix}waiting-indicator-{ix}"))
                                    .child(
                                        Icon::new(IconName::Warning)
                                            .size(IconSize::XSmall)
                                            .color(Color::Warning),
                                    )
                                    .tooltip(Tooltip::text(tooltip_text)),
                            )
                        })
                        .when(
                            has_notifications && !has_running_threads && waiting_thread_count == 0,
                            |this| {
                                this.child(
                                    Icon::new(IconName::Circle)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                            },
                        )
                    })
                    .when(!has_filter, |this| {
                        this.child(
                            div()
                                .when(!is_focused, |this| this.visible_on_hover(&group_name))
                                .child(
                                    Icon::new(disclosure_icon)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    }),
            )
            .children(opaque_window.then(|| gradient_overlay()))
            .child(
                h_flex()
                    .children(opaque_window.then(|| gradient_overlay()))
                    .child(
                        h_flex()
                            .gap_px()
                            .pr_1p5()
                            .child(self.render_new_thread_button(
                                ix,
                                id_prefix,
                                key,
                                &group_name,
                                cx,
                            ))
                            .child(self.render_project_header_ellipsis_menu(
                                ix,
                                id_prefix,
                                key,
                                is_active,
                                has_threads,
                                &group_name,
                                false,
                                cx,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            }),
                    ),
            )
            .on_mouse_down(gpui::MouseButton::Right, {
                let menu_handle = self
                    .project_header_menu_handles
                    .get(&ix)
                    .cloned()
                    .unwrap_or_default();
                move |_, window, cx| {
                    cx.stop_propagation();
                    menu_handle.toggle(window, cx);
                }
            })
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    if event.modifiers().secondary(cx) {
                        this.activate_or_open_workspace_for_group(&key_for_focus, window, cx);
                    } else if !this.has_filter_query(cx) {
                        this.toggle_collapse(&key_for_toggle, window, cx);
                    }
                }),
            )
            .block_mouse_except_scroll();

        if !is_collapsed && !has_threads {
            let compact = Self::is_compact(cx);
            v_flex()
                .w_full()
                .child(header)
                .child(
                    h_flex()
                        .px_2()
                        .gap(px(7.))
                        .when(compact, |this| this.h(Tab::container_height(cx)))
                        .when(!compact, |this| this.pt_1().pb_2())
                        .child(Icon::new(IconName::Circle).size(IconSize::Small).color(
                            Color::Custom(cx.theme().colors().icon_placeholder.opacity(0.1)),
                        ))
                        .child(
                            Label::new("No threads yet")
                                .size(LabelSize::Small)
                                .color(Color::Placeholder),
                        ),
                )
                .into_any_element()
        } else {
            header.into_any_element()
        }
    }

    fn render_new_thread_button(
        &self,
        ix: usize,
        id_prefix: &str,
        key: &ProjectGroupKey,
        group_name: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus_handle = self.focus_handle.clone();

        let menu_handle = self
            .project_header_new_thread_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();

        let button = IconButton::new(
            SharedString::from(format!("{id_prefix}project-header-new-thread-{ix}")),
            IconName::Plus,
        )
        .when(!is_menu_open && !self.has_filter_query(cx), |button| {
            let color = cx.theme().colors();
            button
                .hover_background(color.element_background)
                .active_background(color.element_active)
        })
        .selected_style(ButtonStyle::Tinted(TintColor::Accent))
        .icon_size(IconSize::Small)
        .when(!is_menu_open, |this| this.visible_on_hover(group_name));

        let open_workspaces = self
            .multi_workspace
            .upgrade()
            .map(|mw| {
                mw.read(cx)
                    .workspaces_for_project_group(key, cx)
                    .map(Entity::downgrade)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if open_workspaces.is_empty() {
            let key = key.clone();
            return button
                .tooltip(move |_, cx| {
                    Tooltip::for_action_in("Start New Agent Thread", &NewThread, &focus_handle, cx)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_group_expanded(&key, true, cx);
                    this.selection = None;
                    if let Some(workspace) = this.workspace_for_group(&key, cx) {
                        this.create_new_entry(&workspace, window, cx);
                    } else {
                        this.open_workspace_and_create_entry(
                            &key,
                            NewEntryTarget::LastCreatedKind,
                            window,
                            cx,
                        );
                    }
                }))
                .into_any_element();
        }

        let this = cx.weak_entity();
        let key = key.clone();

        PopoverMenu::new(SharedString::from(format!(
            "{id_prefix}project-header-new-thread-menu-{ix}"
        )))
        .with_handle(menu_handle)
        .trigger_with_tooltip(button, move |_, cx| {
            Tooltip::for_action_in("Start New Agent Thread", &NewThread, &focus_handle, cx)
        })
        .anchor(gpui::Anchor::TopLeft)
        .on_open(Rc::new({
            let this = this.clone();
            move |_window, cx| {
                this.update(cx, |_sidebar, cx| cx.notify()).ok();
            }
        }))
        .menu(move |window, cx| {
            let this = this.clone();
            let key = key.clone();
            let open_workspaces = open_workspaces
                .iter()
                .filter_map(WeakEntity::upgrade)
                .collect::<Vec<_>>();
            let active_workspace = this
                .read_with(cx, |sidebar, cx| {
                    sidebar
                        .multi_workspace
                        .upgrade()
                        .map(|mw| mw.read(cx).workspace().clone())
                })
                .ok()
                .flatten();
            let workspace_labels: Vec<_> = open_workspaces
                .iter()
                .map(|workspace| workspace_menu_worktree_labels(workspace, cx))
                .collect();

            Some(ContextMenu::build(
                window,
                cx,
                move |mut menu, _window, cx| {
                    menu = menu.header("New Thread In…");

                    for (workspace_index, (workspace, labels)) in open_workspaces
                        .iter()
                        .cloned()
                        .zip(workspace_labels.iter().cloned())
                        .enumerate()
                    {
                        let is_active_workspace = active_workspace.as_ref() == Some(&workspace);
                        let tooltip = root_paths_tooltip(&workspace.read(cx).root_paths(cx));
                        menu = menu.custom_entry(
                            move |_window, _cx| {
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .id(("new-thread-worktree", workspace_index))
                                            .min_w_0()
                                            .gap_1()
                                            .children(labels.iter().enumerate().map(
                                                |(label_ix, label)| {
                                                    h_flex()
                                                        .gap_1()
                                                        .when(label_ix > 0, |this| {
                                                            this.child(Label::new("•").alpha(0.25))
                                                        })
                                                        .child(label.render())
                                                        .into_any_element()
                                                },
                                            ))
                                            .tooltip(Tooltip::text(tooltip.clone())),
                                    )
                                    .when(is_active_workspace, |this| {
                                        this.child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .into_any_element()
                            },
                            {
                                let this = this.clone();
                                let key = key.clone();
                                move |window, cx| {
                                    this.update(cx, |sidebar, cx| {
                                        sidebar.set_group_expanded(&key, true, cx);
                                        sidebar.selection = None;
                                        sidebar.create_new_entry(&workspace, window, cx);
                                    })
                                    .ok();
                                }
                            },
                        );
                    }

                    let base_workspaces = worktree_creation_base_workspaces(
                        &key,
                        active_workspace.as_ref(),
                        &open_workspaces,
                        cx,
                    );
                    let mut has_creation_submenu = false;
                    for (base_workspace, is_named) in base_workspaces {
                        // Only offer worktree creation when the base project can
                        // actually create one; otherwise the submenu would expand to
                        // nothing. Mirrors the picker's `creation_blocked_reason`.
                        let creation_blocked = {
                            let project = base_workspace.read(cx).project().read(cx);
                            project.is_via_collab() || project.repositories(cx).is_empty()
                        };
                        if creation_blocked {
                            continue;
                        }
                        let submenu_label = open_workspaces
                            .iter()
                            .position(|workspace| *workspace == base_workspace)
                            .and_then(|workspace_index| workspace_labels.get(workspace_index))
                            .filter(|_| is_named)
                            .map_or_else(
                                || "Create New Worktree…".to_string(),
                                |labels| {
                                    format!(
                                        "Create New Worktree in {}…",
                                        labels.iter().map(|label| label.text()).join(" • ")
                                    )
                                },
                            );
                        if !has_creation_submenu {
                            menu = menu.separator();
                            has_creation_submenu = true;
                        }
                        let this = this.clone();
                        menu = menu.submenu(submenu_label, {
                            move |mut submenu, _window, submenu_cx| {
                                let project = base_workspace.read(submenu_cx).project().clone();
                                let project_ref = project.read(submenu_cx);
                                let has_multiple_repositories =
                                    project_ref.repositories(submenu_cx).len() > 1;
                                let current_branch =
                                    project_ref.active_repository(submenu_cx).and_then(|repo| {
                                        repo.read(submenu_cx)
                                            .branch
                                            .as_ref()
                                            .map(|branch| branch.name().to_string())
                                    });
                                let default_branch = this
                                    .read_with(submenu_cx, |sidebar, cx| {
                                        sidebar.worktree_default_branch(&base_workspace, cx)
                                    })
                                    .ok()
                                    .flatten();

                                let targets = worktree_create_targets(
                                    has_multiple_repositories,
                                    default_branch,
                                    current_branch.as_deref(),
                                );
                                for target in targets {
                                    let label = format!(
                                        "Based on {}",
                                        target.branch_label(
                                            has_multiple_repositories,
                                            current_branch.as_deref(),
                                        )
                                    );
                                    let branch_target = target.branch_target();
                                    let workspace = base_workspace.clone();
                                    submenu = submenu.entry(label, None, move |window, cx| {
                                        create_worktree_in_workspace(
                                            &workspace,
                                            branch_target.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }

                                submenu
                            }
                        });
                    }

                    menu
                },
            ))
        })
        .anchor(gpui::Anchor::TopRight)
        .offset(gpui::Point {
            x: px(0.),
            y: px(1.),
        })
        .into_any_element()
    }

    // Warms `worktree_default_branches` for every open workspace, so the submenu can read the result synchronously when it opens.
    // The cache is keyed by Git identity, not by project group: the Delta checkouts of one group are separate clones with their own refs.
    fn prefetch_worktree_default_branches(&mut self, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspaces = multi_workspace
            .read(cx)
            .workspaces()
            .cloned()
            .collect::<Vec<_>>();
        let mut default_branch_keys = HashSet::new();
        for workspace in workspaces {
            let default_branch_key = git_project_group_key(&workspace, cx);
            self.prefetch_worktree_default_branch(&default_branch_key, &workspace, cx);
            default_branch_keys.insert(default_branch_key);
        }
        self.worktree_default_branches
            .retain(|default_branch_key, _| default_branch_keys.contains(default_branch_key));
    }

    fn worktree_default_branch(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Option<RemoteBranchName> {
        match self
            .worktree_default_branches
            .get(&git_project_group_key(workspace, cx))
        {
            Some(DefaultBranchCache::Resolved(branch)) => branch.clone(),
            _ => None,
        }
    }

    fn prefetch_worktree_default_branch(
        &mut self,
        key: &ProjectGroupKey,
        workspace: &Entity<Workspace>,
        cx: &mut Context<Self>,
    ) {
        // Presence of the key means the group is already pending or resolved. The
        // no-repository case is deliberately not inserted so it retries on a
        // later rebuild once the repository has finished loading.
        if self.worktree_default_branches.contains_key(key) {
            return;
        }
        let Some(repository) = workspace.read(cx).project().read(cx).active_repository(cx) else {
            return;
        };
        let request = repository.update(cx, |repository, _| repository.default_branch(true));
        self.worktree_default_branches
            .insert(key.clone(), DefaultBranchCache::Pending);
        let key = key.clone();
        cx.spawn(async move |this, cx| {
            let default_branch = request.await.ok().and_then(Result::ok).flatten();
            let parsed = default_branch.as_deref().and_then(RemoteBranchName::parse);
            this.update(cx, |sidebar, cx| {
                sidebar
                    .worktree_default_branches
                    .insert(key, DefaultBranchCache::Resolved(parsed));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_project_header_ellipsis_menu(
        &self,
        ix: usize,
        id_prefix: &str,
        project_group_key: &ProjectGroupKey,
        is_active: bool,
        has_threads: bool,
        group_name: &SharedString,
        in_tab: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let multi_workspace = self.multi_workspace.clone();
        let project_group_key = project_group_key.clone();

        let show_multi_project_entries = multi_workspace
            .read_with(cx, |mw, _| {
                project_group_key.host().is_none() && mw.project_group_keys().len() >= 2
            })
            .unwrap_or(false);

        let this = cx.weak_entity();

        let trigger_id = SharedString::from(format!("{id_prefix}-ellipsis-menu-{ix}"));
        let menu_handle = self
            .project_header_menu_handles
            .get(&ix)
            .cloned()
            .unwrap_or_default();
        let is_menu_open = menu_handle.is_deployed();

        PopoverMenu::new(format!("{id_prefix}project-header-menu-{ix}"))
            .with_handle(menu_handle)
            .trigger(
                IconButton::new(trigger_id, IconName::Ellipsis)
                    .when(!is_menu_open && !self.has_filter_query(cx), |button| {
                        let color = cx.theme().colors();
                        button
                            .hover_background(color.element_background)
                            .active_background(color.element_active)
                    })
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .icon_size(IconSize::Small)
                    // Sized like the tab's close button it stands in for.
                    .when(in_tab, |button| {
                        button
                            .shape(ui::IconButtonShape::Square)
                            .size(ButtonSize::None)
                            .icon_color(Color::Muted)
                    })
                    .when(!is_menu_open, |el| el.visible_on_hover(group_name)),
            )
            .on_open(Rc::new({
                let this = this.clone();
                move |_window, cx| {
                    this.update(cx, |_, cx| cx.notify()).ok();
                }
            }))
            .menu(move |window, cx| {
                let multi_workspace = multi_workspace.clone();
                let project_group_key = project_group_key.clone();
                let this_for_menu = this.clone();

                let open_workspaces = multi_workspace
                    .read_with(cx, |multi_workspace, cx| {
                        multi_workspace
                            .workspaces_for_project_group(&project_group_key, cx)
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                // Compute reorder state at menu-open time so it reflects the
                // most recent group ordering.
                let (group_index, total_groups) = multi_workspace
                    .read_with(cx, |mw, _| {
                        let keys = mw.project_group_keys();
                        let index = keys.iter().position(|k| k == &project_group_key);
                        (index, keys.len())
                    })
                    .unwrap_or((None, 0));
                let show_reorder_entries = total_groups >= 2;
                let can_move_up = group_index.is_some_and(|i| i > 0);
                let can_move_down = group_index.is_some_and(|i| i + 1 < total_groups);

                let active_workspace = multi_workspace
                    .read_with(cx, |multi_workspace, _cx| {
                        multi_workspace.workspace().clone()
                    })
                    .ok();
                let workspace_labels: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| workspace_menu_worktree_labels(workspace, cx))
                    .collect();
                let workspace_is_active: Vec<_> = open_workspaces
                    .iter()
                    .map(|workspace| active_workspace.as_ref() == Some(workspace))
                    .collect();

                let menu =
                    ContextMenu::build_persistent(window, cx, move |menu, _window, menu_cx| {
                        let menu = menu.end_slot_action(Box::new(menu::SecondaryConfirm));
                        let weak_menu = menu_cx.weak_entity();

                        let menu = menu.when(show_multi_project_entries, |this| {
                            this.entry(
                                "Open Project in New Window",
                                Some(Box::new(workspace::MoveProjectToNewWindow)),
                                {
                                    let project_group_key = project_group_key.clone();
                                    let multi_workspace = multi_workspace.clone();
                                    move |window, cx| {
                                        multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace
                                                    .open_project_group_in_new_window(
                                                        &project_group_key,
                                                        window,
                                                        cx,
                                                    )
                                                    .detach_and_log_err(cx);
                                            })
                                            .ok();
                                    }
                                },
                            )
                        });

                        let menu = menu
                            .custom_entry(
                                {
                                    move |_window, cx| {
                                        let action = h_flex()
                                            .opacity(0.6)
                                            .children(render_modifiers(
                                                &Modifiers::secondary_key(cx),
                                                PlatformStyle::platform(),
                                                None,
                                                Some(TextSize::Default.rems(cx).into()),
                                                false,
                                            ))
                                            .child(Label::new("-click").color(Color::Muted));

                                        let label = if has_threads {
                                            "Focus Last Project"
                                        } else {
                                            "Focus Project"
                                        };

                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .gap_4()
                                            .child(
                                                Label::new(label)
                                                    .when(is_active, |s| s.color(Color::Disabled)),
                                            )
                                            .child(action)
                                            .into_any_element()
                                    }
                                },
                                {
                                    let project_group_key = project_group_key.clone();
                                    let this = this_for_menu.clone();
                                    move |window, cx| {
                                        if is_active {
                                            return;
                                        }
                                        this.update(cx, |sidebar, cx| {
                                            sidebar.activate_or_open_workspace_for_group(
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        })
                                        .ok();
                                    }
                                },
                            )
                            .selectable(!is_active);

                        let menu = if open_workspaces.is_empty() {
                            menu
                        } else {
                            let mut menu = menu.separator().header("Open Worktrees");

                            for (
                                workspace_index,
                                ((workspace, workspace_label), is_active_workspace),
                            ) in open_workspaces
                                .iter()
                                .cloned()
                                .zip(workspace_labels.iter().cloned())
                                .zip(workspace_is_active.iter().copied())
                                .enumerate()
                            {
                                let activate_multi_workspace = multi_workspace.clone();
                                let close_multi_workspace = multi_workspace.clone();
                                let activate_weak_menu = weak_menu.clone();
                                let close_weak_menu = weak_menu.clone();
                                let activate_workspace = workspace.clone();
                                let tooltip = root_paths_tooltip(
                                    &workspace.read(menu_cx).root_paths(menu_cx),
                                );

                                menu = menu.custom_entry(
                                    move |_window, _cx| {
                                        let close_multi_workspace = close_multi_workspace.clone();
                                        let close_weak_menu = close_weak_menu.clone();
                                        let close_workspace = workspace.clone();
                                        let row_group_name = SharedString::from(format!(
                                            "workspace-menu-row-{workspace_index}"
                                        ));

                                        h_flex()
                                            .group(&row_group_name)
                                            .w_full()
                                            .gap_2()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .id(("open-worktree", workspace_index))
                                                    .min_w_0()
                                                    .gap_1()
                                                    .children(
                                                        workspace_label.iter().enumerate().map(
                                                            |(label_ix, label)| {
                                                                h_flex()
                                                                    .gap_1()
                                                                    .when(label_ix > 0, |this| {
                                                                        this.child(
                                                                            Label::new("•")
                                                                                .alpha(0.25),
                                                                        )
                                                                    })
                                                                    .child(label.render())
                                                                    .into_any_element()
                                                            },
                                                        ),
                                                    )
                                                    .tooltip(Tooltip::text(tooltip.clone())),
                                            )
                                            .when(is_active_workspace, |this| {
                                                this.pr_1().child(
                                                    Icon::new(IconName::Check)
                                                        .size(IconSize::Small)
                                                        .color(Color::Accent),
                                                )
                                            })
                                            .when(!is_active_workspace, |this| {
                                                let close_multi_workspace =
                                                    close_multi_workspace.clone();
                                                let close_weak_menu = close_weak_menu.clone();
                                                let close_workspace = close_workspace.clone();

                                                this.child(
                                                    IconButton::new(
                                                        ("close-workspace", workspace_index),
                                                        IconName::Close,
                                                    )
                                                    .icon_size(IconSize::Small)
                                                    .visible_on_hover(&row_group_name)
                                                    .tooltip(Tooltip::text("Close Worktree"))
                                                    .on_click(move |_, window, cx| {
                                                        cx.stop_propagation();
                                                        window.prevent_default();
                                                        close_multi_workspace
                                                            .update(cx, |multi_workspace, cx| {
                                                                multi_workspace
                                                                    .remove(
                                                                        [close_workspace.clone()],
                                                                        RemovalIntent::CloseProject,
                                                                        window,
                                                                        cx,
                                                                    )
                                                                    .detach_and_log_err(cx);
                                                            })
                                                            .ok();
                                                        close_weak_menu
                                                            .update(cx, |_, cx| {
                                                                cx.emit(DismissEvent)
                                                            })
                                                            .ok();
                                                    }),
                                                )
                                            })
                                            .into_any_element()
                                    },
                                    move |window, cx| {
                                        activate_multi_workspace
                                            .update(cx, |multi_workspace, cx| {
                                                multi_workspace.activate(
                                                    activate_workspace.clone(),
                                                    None,
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                        defer_menu_dismissal(&activate_weak_menu, window, cx);
                                    },
                                );
                            }

                            let shows_worktree_picker = multi_workspace
                                .read_with(menu_cx, |multi_workspace, cx| {
                                    worktree_picker_workspace(
                                        multi_workspace,
                                        &project_group_key,
                                        cx,
                                    )
                                    .is_some()
                                })
                                .unwrap_or(false);
                            if shows_worktree_picker {
                                let multi_workspace = multi_workspace.clone();
                                let project_group_key = project_group_key.clone();
                                let weak_menu = weak_menu.clone();
                                menu = menu.separator();
                                menu = menu.entry("Switch Worktree…", None, move |window, cx| {
                                    let multi_workspace = multi_workspace.clone();
                                    let project_group_key = project_group_key.clone();
                                    let weak_menu = weak_menu.clone();
                                    window.defer(cx, move |window, cx| {
                                        weak_menu.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
                                        window.defer(cx, move |window, cx| {
                                            open_worktree_picker(
                                                &multi_workspace,
                                                &project_group_key,
                                                window,
                                                cx,
                                            );
                                        });
                                    });
                                });
                            }

                            menu
                        };

                        let menu = menu.when(show_reorder_entries, |this| {
                            let move_up_multi_workspace = multi_workspace.clone();
                            let move_up_key = project_group_key.clone();
                            let move_up_weak_menu = weak_menu.clone();
                            let move_down_multi_workspace = multi_workspace.clone();
                            let move_down_key = project_group_key.clone();
                            let move_down_weak_menu = weak_menu.clone();

                            this.separator()
                                .item(
                                    ContextMenuEntry::new("Move Up")
                                        .action(Box::new(MoveProjectUp))
                                        .disabled(!can_move_up)
                                        .handler(move |window, cx| {
                                            move_up_multi_workspace
                                                .update(cx, |mw, cx| {
                                                    mw.move_project_group_up(&move_up_key, cx);
                                                })
                                                .ok();
                                            defer_menu_dismissal(&move_up_weak_menu, window, cx);
                                        }),
                                )
                                .item(
                                    ContextMenuEntry::new("Move Down")
                                        .action(Box::new(MoveProjectDown))
                                        .disabled(!can_move_down)
                                        .handler(move |window, cx| {
                                            move_down_multi_workspace
                                                .update(cx, |mw, cx| {
                                                    mw.move_project_group_down(&move_down_key, cx);
                                                })
                                                .ok();
                                            defer_menu_dismissal(&move_down_weak_menu, window, cx);
                                        }),
                                )
                        });

                        let project_group_key = project_group_key.clone();
                        let remove_multi_workspace = multi_workspace.clone();
                        menu.separator().entry("Remove", None, move |window, cx| {
                            remove_multi_workspace
                                .update(cx, |multi_workspace, cx| {
                                    multi_workspace
                                        .remove_project_group(&project_group_key, window, cx)
                                        .detach_and_log_err(cx);
                                })
                                .ok();
                            defer_menu_dismissal(&weak_menu, window, cx);
                        })
                    });

                let this = this.clone();

                window
                    .subscribe(&menu, cx, move |_, _: &gpui::DismissEvent, _window, cx| {
                        this.update(cx, |_, cx| cx.notify()).ok();
                    })
                    .detach();

                Some(menu)
            })
            .anchor(gpui::Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.),
                y: px(1.),
            })
            .into_any_element()
    }

    fn render_sticky_header(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.list_state.logical_scroll_top();

        let &header_idx = self
            .contents
            .project_header_indices
            .iter()
            .rev()
            .find(|&&idx| idx <= scroll_top.item_ix)?;

        let needs_sticky = header_idx < scroll_top.item_ix
            || (header_idx == scroll_top.item_ix && scroll_top.offset_in_item > px(0.));

        if !needs_sticky {
            return None;
        }

        let ListEntry::ProjectHeader {
            key,
            label,
            highlight_positions,
            has_running_threads,
            waiting_thread_count,
            has_notifications,
            is_active,
            has_threads,
        } = self.contents.entries.get(header_idx)?
        else {
            return None;
        };

        let is_focused = self.focus_handle.is_focused(window);
        let is_selected = is_focused && self.selection == Some(header_idx);

        let header_element = self.render_project_header(
            header_idx,
            true,
            key,
            &label,
            &highlight_positions,
            *has_running_threads,
            *waiting_thread_count,
            *has_notifications,
            *is_active,
            is_selected,
            *has_threads,
            cx,
        );

        let top_offset = self
            .contents
            .project_header_indices
            .iter()
            .find(|&&idx| idx > header_idx)
            .and_then(|&next_idx| {
                let bounds = self.list_state.bounds_for_item(next_idx)?;
                let viewport = self.list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                let header_height = bounds.size.height;
                (y_in_viewport < header_height).then_some(y_in_viewport - header_height)
            })
            .unwrap_or(px(0.));

        let color = cx.theme().colors();
        let background = color.panel_background_for_overlay();

        let element = v_flex()
            .absolute()
            .top(top_offset)
            .left_0()
            .w_full()
            .bg(background)
            .border_b_1()
            .border_color(color.border.opacity(0.5))
            .child(header_element)
            .shadow_sm()
            .into_any_element();

        Some(element)
    }

    fn toggle_collapse(
        &mut self,
        project_group_key: &ProjectGroupKey,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_collapsed = self.is_group_collapsed(project_group_key, cx);
        self.set_group_expanded(project_group_key, is_collapsed, cx);
        self.update_entries(cx);
    }

    fn dispatch_context(&self, window: &Window, cx: &Context<Self>) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("ThreadsSidebar");
        dispatch_context.add("menu");

        let is_archived_search_focused = matches!(&self.view, SidebarView::Archive(archive) if archive.read(cx).is_filter_editor_focused(window, cx));

        let is_renaming = self.rename_editor.focus_handle(cx).is_focused(window);

        let identifier = if self.filter_editor.focus_handle(cx).is_focused(window)
            || is_archived_search_focused
        {
            "searching"
        } else if is_renaming {
            "editing"
        } else {
            "not_searching"
        };

        dispatch_context.add(identifier);
        dispatch_context
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            return;
        }

        if let SidebarView::Archive(archive) = &self.view {
            let has_selection = archive.read(cx).has_selection();
            if !has_selection {
                archive.update(cx, |view, cx| view.focus_filter_editor(window, cx));
            }
        } else if self.selection.is_none() {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
            return;
        }

        if self.filter_editor.read(cx).is_focused(window) {
            if self.reset_filter_editor_text(window, cx) {
                self.selection = None;
                self.update_entries(cx);
                return;
            }

            if self.selection.is_none() {
                self.select_first_entry();
            }
            if self.selection.is_some() {
                self.focus_handle.focus(window, cx);
                cx.notify();
            }
            return;
        }

        if self.reset_filter_editor_text(window, cx) {
            self.update_entries(cx);
        } else {
            self.selection = None;
            self.filter_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn focus_sidebar_filter(
        &mut self,
        _: &FocusSidebarFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        if let SidebarView::Archive(archive) = &self.view {
            archive.update(cx, |view, cx| {
                view.clear_selection();
                view.focus_filter_editor(window, cx);
            });
        } else {
            self.filter_editor.focus_handle(cx).focus(window, cx);
        }

        cx.notify();
    }

    fn reset_filter_editor_text(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.filter_editor.update(cx, |editor, cx| {
            if editor.buffer().read(cx).len(cx).0 > 0 {
                editor.set_text("", window, cx);
                true
            } else {
                false
            }
        })
    }

    fn has_filter_query(&self, cx: &App) -> bool {
        !self.filter_editor.read(cx).text(cx).is_empty()
    }

    fn is_compact(cx: &App) -> bool {
        AgentSettings::get_global(cx).threads_sidebar.compact
    }

    fn start_renaming_entry(
        &mut self,
        ix: usize,
        target: RenameTarget,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename_target == Some(target) {
            self.rename_editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor.focus_handle(cx).focus(window, cx);
            });
            return;
        }
        if self.rename_target.is_some() {
            self.finish_entry_rename(window, cx);
        }

        self.selection = Some(ix);
        self.rename_target = Some(target);
        self.suppress_next_rename_edit = true;
        self.list_state.scroll_to_reveal_item(ix);
        self.rename_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn handle_rename_editor_event(
        &mut self,
        title_editor: &Entity<Editor>,
        event: &editor::EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            editor::EditorEvent::BufferEdited => {
                if self.suppress_next_rename_edit {
                    self.suppress_next_rename_edit = false;
                    return;
                }
                if !title_editor.read(cx).is_focused(window) {
                    return;
                }
                let Some(target) = self.rename_target else {
                    return;
                };
                match target {
                    RenameTarget::Thread(thread_id) => {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.edit_title(thread_id, title_editor, cx);
                        });
                    }
                    RenameTarget::Terminal(terminal_id) => {
                        let new_title = title_editor.read(cx).text(cx).into();
                        self.apply_terminal_rename(terminal_id, new_title, cx);
                    }
                }
            }
            editor::EditorEvent::Blurred => {
                self.finish_entry_rename(window, cx);
            }
            _ => {}
        }
    }

    fn sync_thread_rename(
        &self,
        thread_id: ThreadId,
        title: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let open_view = multi_workspace.read(cx).workspaces().find_map(|workspace| {
            let panel = workspace.read(cx).panel::<AgentPanel>(cx)?;
            panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)?
                .read(cx)
                .root_thread_view()
        });
        if let Some(view) = open_view {
            view.update(cx, |view, cx| view.sync_renamed_title(title, window, cx));
            return;
        }

        let store = ThreadMetadataStore::global(cx);
        let Some(metadata) = store.read(cx).entry(thread_id) else {
            return;
        };
        let Some(session_id) = metadata.session_id.clone() else {
            return;
        };
        let agent = Agent::from(metadata.agent_id.clone());
        if agent.is_native() || !cx.has_flag::<AcpBetaFeatureFlag>() {
            return;
        }
        let workspace = multi_workspace
            .read(cx)
            .workspaces()
            .find(|workspace| workspace_matches_thread(workspace, metadata, cx))
            .cloned()
            .or_else(|| {
                self.find_open_workspace_for_thread(metadata, cx)
                    .map(|(_, workspace)| workspace)
            });
        let Some(workspace) = workspace else { return };
        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let connections = panel.read(cx).connection_store().clone();
        let server = agent.server(<dyn fs::Fs>::global(cx), ThreadStore::global(cx));
        let entry = connections.update(cx, |connections, cx| {
            connections.request_connection(agent, server, cx)
        });
        let connection = entry.read(cx).wait_for_connection();
        store
            .update(cx, |store, cx| {
                store.sync_session_title(thread_id, session_id, title, connection, cx)
            })
            .detach_and_notify_err(workspace.downgrade(), window, cx);
    }

    fn apply_terminal_rename(
        &mut self,
        terminal_id: TerminalId,
        title: SharedString,
        cx: &mut Context<Self>,
    ) {
        let mut found = false;
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
            for workspace in workspaces {
                if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx)
                    && agent_panel.update(cx, |agent_panel, cx| {
                        agent_panel.rename_terminal(terminal_id, title.clone(), cx)
                    })
                {
                    found = true;
                }
            }
        }

        if !found {
            TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.rename_terminal(terminal_id, title, cx);
            });
        }
    }

    fn finish_entry_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.rename_target.take() else {
            return false;
        };
        if let RenameTarget::Thread(thread_id) = target
            && let Some(title) = ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.finish_title_edit(thread_id, &self.rename_editor, cx)
            })
        {
            self.sync_thread_rename(thread_id, title, window, cx);
        }
        if Self::in_agent_panel(cx) {
            // A blur ends the rename too; focus then already went where the user wanted.
            if self.rename_editor.focus_handle(cx).is_focused(window)
                && let Some(workspace) = self.active_workspace(cx)
            {
                workspace.update(cx, |workspace, cx| {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                });
            }
        } else {
            self.focus_handle.focus(window, cx);
        }
        self.update_entries(cx);
        true
    }

    fn editor_move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        self.select_next(&SelectNext, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        self.select_previous(&SelectPrevious, window, cx);
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn editor_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_none() {
            self.select_next(&SelectNext, window, cx);
        }
        if self.selection.is_some() {
            self.focus_handle.focus(window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.selection {
            Some(ix) if ix + 1 < self.contents.entries.len() => ix + 1,
            Some(_) if !self.contents.entries.is_empty() => 0,
            None if !self.contents.entries.is_empty() => 0,
            _ => return,
        };
        self.selection = Some(next);
        self.list_state.scroll_to_reveal_item(next);
        cx.notify();
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        match self.selection {
            Some(0) => {
                self.selection = None;
                self.filter_editor.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
            Some(ix) => {
                self.selection = Some(ix - 1);
                self.list_state.scroll_to_reveal_item(ix - 1);
                cx.notify();
            }
            None if !self.contents.entries.is_empty() => {
                let last = self.contents.entries.len() - 1;
                self.selection = Some(last);
                self.list_state.scroll_to_reveal_item(last);
                cx.notify();
            }
            None => {}
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.contents.entries.is_empty() {
            self.selection = Some(0);
            self.list_state.scroll_to_reveal_item(0);
            cx.notify();
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.contents.entries.len().checked_sub(1) {
            self.selection = Some(last);
            self.list_state.scroll_to_reveal_item(last);
            cx.notify();
        }
    }

    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_entry_rename(window, cx) {
            return;
        }

        let Some(ix) = self.selection else { return };
        let Some(entry) = self.contents.entries.get(ix) else {
            return;
        };

        match entry {
            ListEntry::ProjectHeader { key, .. } => {
                let key = key.clone();
                self.toggle_collapse(&key, window, cx);
            }
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, false, None, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            None,
                            Vec::new(),
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, false, window, cx);
            }
        }
    }

    fn workspace_stores(&self, cx: &App) -> Vec<Entity<workspace::WorkspaceStore>> {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return Vec::new();
        };
        let mut stores = Vec::new();
        for workspace in multi_workspace.read(cx).workspaces() {
            let store = workspace.read(cx).app_state().workspace_store.clone();
            if !stores.contains(&store) {
                stores.push(store);
            }
        }
        stores
    }

    fn registered_workspaces(
        stores: &[Entity<workspace::WorkspaceStore>],
        cx: &App,
    ) -> Vec<(gpui::AnyWindowHandle, Entity<Workspace>)> {
        // The live Window may already be leased by the caller. The existing
        // workspace registry provides model handles without reading its root.
        let windows = cx.windows();
        let mut seen = HashSet::<EntityId>::default();
        let mut workspaces = Vec::new();
        for store in stores {
            for (registered_window, weak_workspace) in store.read(cx).workspaces_with_windows() {
                let Some(window) = windows
                    .iter()
                    .copied()
                    .find(|window| window.window_id() == registered_window.window_id())
                else {
                    continue;
                };
                if window.downcast::<MultiWorkspace>().is_none() {
                    continue;
                }
                let Some(workspace) = weak_workspace.upgrade() else {
                    continue;
                };
                if seen.insert(workspace.entity_id()) {
                    workspaces.push((window, workspace));
                }
            }
        }
        workspaces
    }

    fn find_workspace_across_windows(
        &self,
        cx: &App,
        predicate: impl Fn(&Entity<Workspace>, &App) -> bool,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        Self::registered_workspaces(&self.workspace_stores(cx), cx)
            .into_iter()
            .find_map(|(window, workspace)| {
                let window = window.downcast::<MultiWorkspace>()?;
                // The registry can outlive a workspace's membership in the window.
                let owner = workspace.read(cx).multi_workspace()?.upgrade()?;
                if !owner.read(cx).workspaces().any(|held| held == &workspace) {
                    return None;
                }
                predicate(&workspace, cx).then_some((window, workspace))
            })
    }

    fn find_workspace_in_current_window(
        &self,
        cx: &App,
        predicate: impl Fn(&Entity<Workspace>, &App) -> bool,
    ) -> Option<Entity<Workspace>> {
        self.multi_workspace.upgrade().and_then(|multi_workspace| {
            multi_workspace
                .read(cx)
                .workspaces()
                .find(|workspace| predicate(workspace, cx))
                .cloned()
        })
    }

    fn workspace_for_thread_paths(
        &self,
        folder_paths: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let multi_workspace = multi_workspace.read(cx);
        match remote_connection {
            Some(connection) => {
                multi_workspace.workspace_for_paths(folder_paths, Some(connection), cx)
            }
            None => multi_workspace.local_workspace_for_paths(folder_paths, cx),
        }
    }

    fn load_agent_thread_in_workspace(
        workspace: &Entity<Workspace>,
        metadata: &ThreadMetadata,
        focus: bool,
        restore_guard: Option<ArchiveRestoreGuard>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let load_thread = |agent_panel: Entity<AgentPanel>,
                           metadata: &ThreadMetadata,
                           focus: bool,
                           window: &mut Window,
                           cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    Agent::from(metadata.agent_id.clone()),
                    metadata.thread_id,
                    Some(metadata.folder_paths().clone()),
                    metadata.title.clone(),
                    focus,
                    AgentThreadSource::Sidebar,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            load_thread(agent_panel, metadata, focus, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            return;
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |_cx| {
            let panel = AgentPanel::load(workspace.clone(), async_window_cx.clone()).await?;

            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                let panel = workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel.clone()
                });
                load_thread(panel, &metadata, focus, window, cx);
                if focus {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            })?;
            drop(restore_guard);

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_closed_native_thread_as_markdown(
        session_id: &acp::SessionId,
        title: Option<SharedString>,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));

        let thread_title = title
            .map(|t| t.to_string())
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.to_string());

        let workspace = workspace.clone();

        window
            .spawn(cx, async move |cx| {
                let db_thread = load_task.await?;
                let Some(db_thread) = db_thread else {
                    anyhow::bail!("Thread not found in database");
                };

                let markdown = db_thread.to_markdown();

                cx.update(|window, cx| {
                    agent_ui::open_markdown_in_workspace(
                        thread_title,
                        markdown,
                        workspace,
                        window,
                        cx,
                    )
                })?
                .await
            })
            .detach_and_log_err(cx);
    }

    fn show_thread_title_toast(workspace: Entity<Workspace>, message: &'static str, cx: &mut App) {
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _cx| {
                this.icon(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Warning),
                )
                .dismiss_button(true)
            });
            workspace.toggle_status_toast(toast, cx);
        });
    }

    fn show_no_thread_summary_model_toast(workspace: Entity<Workspace>, cx: &mut App) {
        Self::show_thread_title_toast(
            workspace,
            "No model is configured for summarizing thread titles.",
            cx,
        );
    }

    fn regenerate_thread_title(
        &mut self,
        session_id: &acp::SessionId,
        thread_id: ThreadId,
        folder_paths: PathList,
        thread_workspace: Option<Entity<Workspace>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = thread_workspace
            .as_ref()
            .and_then(|w| w.read(cx).panel::<AgentPanel>(cx))
        {
            match panel.update(cx, |panel, cx| panel.regenerate_thread_title(thread_id, cx)) {
                ThreadTitleRegenerationResult::Started
                | ThreadTitleRegenerationResult::AlreadyGenerating => return,
                ThreadTitleRegenerationResult::NoModel => {
                    if let Some(workspace) = self.active_workspace(cx) {
                        Self::show_no_thread_summary_model_toast(workspace, cx);
                    }
                    return;
                }
                ThreadTitleRegenerationResult::NotOpen => {}
            }
        }

        let Some(model) = LanguageModelRegistry::read_global(cx).thread_summary_model(cx) else {
            if let Some(workspace) = self.active_workspace(cx) {
                Self::show_no_thread_summary_model_toast(workspace, cx);
            }
            return;
        };

        if self.regenerating_titles.contains_key(&thread_id) {
            return;
        }

        let temperature = AgentSettings::temperature_for_model(&model, cx);

        let thread_store = ThreadStore::global(cx);
        let load_task =
            thread_store.update(cx, |store, cx| store.load_thread(session_id.clone(), cx));
        let session_id = session_id.clone();

        cx.notify();

        let generation = cx.spawn(async move |this, cx| {
            let result: anyhow::Result<SharedString> = async {
                let Some(db_thread) = load_task.await? else {
                    anyhow::bail!("Thread not found in database");
                };

                let request = agent::build_thread_title_request(
                    &session_id,
                    &db_thread.messages,
                    temperature,
                );
                let title =
                    SharedString::from(agent::stream_thread_title(model, request, cx).await?);

                let Some(mut db_thread) = thread_store
                    .update(cx, |store, cx| store.load_thread(session_id.clone(), cx))
                    .await?
                else {
                    anyhow::bail!("Thread not found in database");
                };
                db_thread.title = title.clone();

                thread_store
                    .update(cx, |store, cx| {
                        store.save_thread(session_id, db_thread, folder_paths, cx)
                    })
                    .await?;

                anyhow::Ok(title)
            }
            .await;

            let title = result.log_err();
            this.update(cx, |this, cx| {
                this.regenerating_titles.remove(&thread_id);
                match title {
                    Some(title) => {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.set_generated_title(thread_id, title, cx);
                        });
                    }
                    None => {
                        if let Some(workspace) = this.active_workspace(cx) {
                            Self::show_thread_title_toast(
                                workspace,
                                "Failed to regenerate thread title.",
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.regenerating_titles.insert(thread_id, generation);
    }

    fn is_thread_active_in_workspace(
        &self,
        thread_id: &ThreadId,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        self.active_workspace(cx).as_ref() == Some(workspace)
            && self.active_entry.as_ref().is_some_and(|entry| {
                entry.is_active_thread(thread_id) && entry.workspace() == workspace
            })
    }

    fn activate_thread_locally(
        &mut self,
        metadata: &ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        restore_guard: Option<ArchiveRestoreGuard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };

        if self.is_thread_active_in_workspace(&metadata.thread_id, workspace, cx) {
            workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
            return true;
        }

        // Set active_entry eagerly so the sidebar highlight updates
        // immediately, rather than waiting for a deferred AgentPanel
        // event which can race with ActiveWorkspaceChanged clearing it.
        self.active_entry = Some(ActiveEntry::Thread {
            thread_id: metadata.thread_id,
            session_id: metadata.session_id.clone(),
            workspace: workspace.clone(),
        });
        self.record_thread_access(&metadata.thread_id);
        self.pending_thread_activation = Some(metadata.thread_id);

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        Self::load_agent_thread_in_workspace(workspace, metadata, true, restore_guard, window, cx);

        self.update_entries(cx);
        true
    }

    fn activate_thread_in_other_window(
        &self,
        metadata: ThreadMetadata,
        workspace: Entity<Workspace>,
        target_window: WindowHandle<MultiWorkspace>,
        restore_guard: Option<ArchiveRestoreGuard>,
        cx: &mut Context<Self>,
    ) -> bool {
        let target_session_id = metadata.session_id.clone();
        let metadata_thread_id = metadata.thread_id;

        let activated = target_window
            .update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                multi_workspace.activate(workspace.clone(), None, window, cx);
                Self::load_agent_thread_in_workspace(
                    &workspace,
                    &metadata,
                    true,
                    restore_guard,
                    window,
                    cx,
                );
            })
            .log_err()
            .is_some();

        if activated {
            if let Some(target_sidebar) = target_window
                .read(cx)
                .ok()
                .and_then(|multi_workspace| {
                    multi_workspace.sidebar().map(|sidebar| sidebar.to_any())
                })
                .and_then(|sidebar| sidebar.downcast::<Self>().ok())
            {
                target_sidebar.update(cx, |sidebar, cx| {
                    sidebar.pending_thread_activation = Some(metadata_thread_id);
                    sidebar.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata_thread_id,
                        session_id: target_session_id,
                        workspace,
                    });
                    sidebar.record_thread_access(&metadata_thread_id);
                    sidebar.update_entries(cx);
                });
            }
        }
        activated
    }

    fn activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        workspace: &Entity<Workspace>,
        retain: bool,
        restore_guard: Option<ArchiveRestoreGuard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .find_workspace_in_current_window(cx, |candidate, _| candidate == workspace)
            .is_some()
        {
            return self.activate_thread_locally(
                &metadata,
                workspace,
                retain,
                restore_guard,
                window,
                cx,
            );
        }

        let Some((target_window, workspace)) =
            self.find_workspace_across_windows(cx, |candidate, _| candidate == workspace)
        else {
            return false;
        };

        self.activate_thread_in_other_window(metadata, workspace, target_window, restore_guard, cx)
    }

    fn open_workspace_and_activate_thread(
        &mut self,
        metadata: ThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        restore_guard: Option<ArchiveRestoreGuard>,
        restore_notices: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            if metadata.archived {
                self.finish_archive_thread_activation(metadata.thread_id, false, window, cx);
            }
            return;
        };

        let active_workspace = multi_workspace.read(cx).workspace().clone();
        let Some(host) =
            self.restore_project_group_host_for_open(project_group_key, &active_workspace, cx)
        else {
            if metadata.archived {
                self.finish_archive_thread_activation(metadata.thread_id, false, window, cx);
            }
            return;
        };
        let pending_thread_id = metadata.thread_id;
        let archived = metadata.archived;
        // Mark the pending thread activation so rebuild_contents
        // preserves the Thread active_entry during loading and
        // reconciliation cannot synthesize an empty fallback draft.
        self.pending_thread_activation = Some(pending_thread_id);

        let provisional_key = Some(project_group_key.clone());
        let mut connection_modal_id = None;

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| {
                    let (task, modal_id) = remote_connection::connect_with_modal_scoped(
                        &active_workspace,
                        options,
                        window,
                        cx,
                    );
                    connection_modal_id = modal_id;
                    task
                },
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });
        let connection_modal = connection_modal_id.map(|id| (active_workspace.clone(), id));

        let task = cx.spawn_in(window, {
            let restore_guard = restore_guard.clone();
            async move |this, cx| {
                let result = open_task.await;
                if let Some(modal_id) = connection_modal_id {
                    remote_connection::dismiss_owned_connection_modal(&active_workspace, modal_id, cx);
                }

                if result.is_err() {
                    this.update_in(cx, |this, window, cx| {
                        if this.pending_thread_activation == Some(pending_thread_id) {
                            this.pending_thread_activation = None;
                        }
                        if archived {
                            this.finish_archive_thread_activation(
                                pending_thread_id,
                                false,
                                window,
                                cx,
                            );
                        }
                    })
                    .ok();
                }

                let workspace = result?;
                this.update_in(cx, |this, window, cx| {
                    let activated = this.activate_thread(
                        metadata,
                        &workspace,
                        false,
                        restore_guard,
                        window,
                        cx,
                    );
                    if archived {
                        this.finish_archive_thread_activation(
                            pending_thread_id,
                            activated,
                            window,
                            cx,
                        );
                    }
                    if activated && !restore_notices.is_empty() {
                        workspace.update(cx, |workspace, cx| {
                            struct ArchiveBranchRestoreNotice;
                            for (index, notice) in restore_notices.into_iter().enumerate() {
                                let id = NotificationId::composite::<ArchiveBranchRestoreNotice>(
                                    format!("{}-{index}", pending_thread_id.to_key_string()),
                                );
                                workspace.show_toast(Toast::new(id, notice).autohide(), cx);
                            }
                        });
                    }
                })?;
                anyhow::Ok(())
            }
        });
        if archived {
            self.restoring_tasks.insert(
                pending_thread_id,
                ArchiveRestoreTask {
                    _task: cx.spawn_in(window, async move |this, cx| {
                        let result = task.await;
                        this.update_in(cx, |this, _, _| {
                            this.restoring_tasks.remove(&pending_thread_id);
                        })
                        .ok();
                        drop(restore_guard);
                        result.log_err();
                    }),
                    cancel: None,
                    connection_modal,
                },
            );
        } else {
            task.detach_and_log_err(cx);
        }
    }

    fn find_open_workspace_for_thread(
        &self,
        thread: &ThreadMetadata,
        cx: &App,
    ) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
        self.find_workspace_across_windows(cx, |workspace, cx| {
            workspace_matches_thread(workspace, thread, cx)
        })
    }

    fn finish_archive_thread_activation(
        &mut self,
        thread_id: ThreadId,
        activated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if activated {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| store.unarchive(thread_id, cx));
            self.show_thread_list(window, cx);
        } else if let SidebarView::Archive(view) = &self.view {
            view.update(cx, |view, cx| view.clear_restoring(&thread_id, cx));
        }
    }

    fn open_thread_from_archive(
        &mut self,
        metadata: ThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = metadata.thread_id;
        let store = ThreadMetadataStore::global(cx);
        let restore_guard = store.update(cx, |store, _| store.begin_archive_restore(thread_id));
        let Some(restore_guard) = restore_guard else {
            let message = if store.read(cx).is_archive_cleanup_pending(thread_id) {
                "This thread is pending deletion. Retry Delete in thread history."
            } else {
                "This thread is already being restored."
            };
            if let Some(workspace) = self.active_workspace(cx) {
                workspace.update(cx, |workspace, cx| {
                    struct RestoreArchivedThreadBlocked;
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<RestoreArchivedThreadBlocked>(),
                            message,
                        )
                        .autohide(),
                        cx,
                    );
                });
            }
            if !self.restoring_tasks.contains_key(&thread_id) {
                self.finish_archive_thread_activation(thread_id, false, window, cx);
            }
            return;
        };
        let weak_archive_view = match &self.view {
            SidebarView::Archive(view) => Some(view.downgrade()),
            _ => None,
        };

        if metadata.folder_paths().paths().is_empty() && metadata.remote_connection.is_none() {
            let local_workspace = self
                .active_workspace(cx)
                .filter(|workspace| workspace.read(cx).project().read(cx).is_local())
                .or_else(|| self.workspace_for_thread_paths(metadata.folder_paths(), None, cx));

            let restore_guard = Some(restore_guard);
            if let Some(workspace) = local_workspace {
                let activated = self.activate_thread_locally(
                    &metadata,
                    &workspace,
                    false,
                    restore_guard,
                    window,
                    cx,
                );
                self.finish_archive_thread_activation(thread_id, activated, window, cx);
            } else if let Some((target_window, workspace)) =
                self.find_open_workspace_for_thread(&metadata, cx)
            {
                let activated = self.activate_thread_in_other_window(
                    metadata,
                    workspace,
                    target_window,
                    restore_guard,
                    cx,
                );
                self.finish_archive_thread_activation(thread_id, activated, window, cx);
            } else {
                let path_list = metadata.folder_paths().clone();
                let key = ProjectGroupKey::from_worktree_paths(
                    &metadata.worktree_paths,
                    metadata.remote_connection.clone(),
                );
                self.open_workspace_and_activate_thread(
                    metadata,
                    path_list,
                    &key,
                    restore_guard,
                    Vec::new(),
                    window,
                    cx,
                );
            }
            return;
        }

        let source_workspace = self.active_workspace(cx).map(|workspace| workspace.downgrade());
        let pending_archive = store.read(cx).cancel_pending_archive(thread_id);

        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
        let restore_task = cx.spawn_in(window, async move |this, cx| {
            let result: anyhow::Result<bool> = async {
                if let Some(pending_archive) = pending_archive {
                    pending_archive.await;
                }
                if cancel_rx.is_closed() {
                    return Ok(false);
                }
                let metadata = store
                    .read_with(&*cx, |store, _| store.entry(thread_id).cloned())
                    .context("thread no longer exists")?;
                let archived_worktrees: Vec<_> = if metadata.archived {
                    store
                        .read_with(&*cx, |store, cx| {
                            store.get_archived_worktrees_for_thread(thread_id, cx)
                        })
                        .await?
                } else {
                    Vec::new()
                };

                if cancel_rx.is_closed() {
                    return Ok(false);
                }
                if archived_worktrees.is_empty() {
                    this.update_in(cx, |this, window, cx| {
                        this.restoring_tasks.remove(&thread_id);

                        let current_workspace = this
                            .find_workspace_in_current_window(cx, |workspace, cx| {
                                workspace_matches_thread(workspace, &metadata, cx)
                            });

                        if let Some(workspace) = current_workspace {
                            let activated = this.activate_thread_locally(
                                &metadata,
                                &workspace,
                                false,
                                Some(restore_guard),
                                window,
                                cx,
                            );
                            this.finish_archive_thread_activation(thread_id, activated, window, cx);
                        } else if let Some((target_window, workspace)) =
                            this.find_open_workspace_for_thread(&metadata, cx)
                        {
                            let activated = this.activate_thread_in_other_window(
                                metadata,
                                workspace,
                                target_window,
                                Some(restore_guard),
                                cx,
                            );
                            this.finish_archive_thread_activation(thread_id, activated, window, cx);
                        } else {
                            let path_list = metadata.folder_paths().clone();
                            let key = ProjectGroupKey::from_worktree_paths(
                                &metadata.worktree_paths,
                                metadata.remote_connection.clone(),
                            );
                            this.open_workspace_and_activate_thread(
                                metadata,
                                path_list,
                                &key,
                                Some(restore_guard),
                                Vec::new(),
                                window,
                                cx,
                            );
                        }
                    })?;
                    return Ok(true);
                }

                let remote_connection = cx.update(|_window, cx| {
                    restore_archived_worktree_remote_connection(
                        metadata.remote_connection.clone(),
                        cx,
                    )
                })??;
                let mut restore_notices = Vec::new();
                for row in &archived_worktrees {
                    let restored = thread_worktree_archive::restore_archived_worktree(
                        thread_id,
                        row,
                        remote_connection.as_ref(),
                        cancel_rx.clone(),
                        &mut *cx,
                    )
                    .await?;
                    if let Some((_, Some(notice))) = restored {
                        restore_notices.push(notice);
                    }
                    if cancel_rx.is_closed() {
                        return Ok(false);
                    }
                }

                let updated_metadata = store
                    .read_with(&*cx, |store, _| store.entry(thread_id).cloned())
                    .ok_or_else(|| anyhow::anyhow!("thread no longer exists"))?;
                let new_paths = updated_metadata.folder_paths().clone();
                let key = ProjectGroupKey::from_worktree_paths(
                    &updated_metadata.worktree_paths,
                    updated_metadata.remote_connection.clone(),
                );

                this.update_in(cx, |this, window, cx| {
                    this.restoring_tasks.remove(&thread_id);
                    this.open_workspace_and_activate_thread(
                        updated_metadata,
                        new_paths,
                        &key,
                        Some(restore_guard),
                        restore_notices,
                        window,
                        cx,
                    );
                })?;

                Ok(true)
            }
            .await;
            let failure = match result {
                Ok(true) => return,
                Ok(false) => None,
                Err(error)
                    if cancel_rx.is_closed()
                        && matches!(
                            error.root_cause().to_string().as_str(),
                            "worktree restoration was canceled" | "archive Git read was canceled"
                        ) =>
                {
                    None
                }
                Err(error) => Some(error),
            };
            if let Some(error) = &failure {
                log::error!("Failed to restore worktree: {error:#}");
            }
            this.update(cx, |this, cx| {
                this.restoring_tasks.remove(&thread_id);
                if let Some(weak_archive_view) = &weak_archive_view {
                    weak_archive_view
                        .update(cx, |view, cx| view.clear_restoring(&thread_id, cx))
                        .ok();
                }
            })
            .ok();
            if let (Some(error), Some(workspace)) = (failure, source_workspace) {
                workspace
                    .update(cx, |workspace, cx| {
                        struct RestoreWorktreeErrorToast;
                        workspace.show_toast(
                            Toast::new(
                                NotificationId::unique::<RestoreWorktreeErrorToast>(),
                                format!("Failed to restore worktree: {error:#}"),
                            )
                            .autohide(),
                            cx,
                        );
                    })
                    .ok();
            }
        });
        self.restoring_tasks.insert(
            thread_id,
            ArchiveRestoreTask {
                _task: restore_task,
                cancel: Some(cancel_tx),
                connection_modal: None,
            },
        );
    }

    fn expand_selected_entry(
        &mut self,
        _: &SelectChild,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                    self.update_entries(cx);
                } else if ix + 1 < self.contents.entries.len() {
                    self.selection = Some(ix + 1);
                    self.list_state.scroll_to_reveal_item(ix + 1);
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn collapse_selected_entry(
        &mut self,
        _: &SelectParent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => {
                let key = key.clone();
                if !self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, false, cx);
                    self.update_entries(cx);
                }
            }
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => {
                for i in (0..ix).rev() {
                    if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(i)
                    {
                        let key = key.clone();
                        self.selection = Some(i);
                        self.set_group_expanded(&key, false, cx);
                        self.update_entries(cx);
                        break;
                    }
                }
            }
            None => {}
        }
    }

    fn toggle_selected_fold(
        &mut self,
        _: &editor::actions::ToggleFold,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else { return };

        // Find the group header for the current selection.
        let header_ix = match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { .. }) => Some(ix),
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => (0..ix).rev().find(|&i| {
                matches!(
                    self.contents.entries.get(i),
                    Some(ListEntry::ProjectHeader { .. })
                )
            }),
            None => None,
        };

        if let Some(header_ix) = header_ix {
            if let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_ix)
            {
                let key = key.clone();
                if self.is_group_collapsed(&key, cx) {
                    self.set_group_expanded(&key, true, cx);
                } else {
                    self.selection = Some(header_ix);
                    self.set_group_expanded(&key, false, cx);
                }
                self.update_entries(cx);
            }
        }
    }

    fn fold_all(
        &mut self,
        _: &editor::actions::FoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, _cx| {
                mw.set_all_groups_expanded(false);
            });
        }
        self.update_entries(cx);
    }

    fn unfold_all(
        &mut self,
        _: &editor::actions::UnfoldAll,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, _cx| {
                mw.set_all_groups_expanded(true);
            });
        }
        self.update_entries(cx);
    }

    fn stop_thread(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();
        for workspace in workspaces {
            if let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                let cancelled =
                    agent_panel.update(cx, |panel, cx| panel.cancel_thread(thread_id, cx));
                if cancelled {
                    return;
                }
            }
        }
    }

    /// Find the entry to select after the entry at `current_position` is
    /// removed: the nearest activatable entry in the same project section,
    /// below first, then above. Only when that section has no other
    /// activatable entry, the nearest one in the whole list.
    fn neighboring_activatable_entry(
        &self,
        current_position: usize,
        cx: &App,
    ) -> Option<ActivatableEntry> {
        let entries = &self.contents.entries;
        let is_header = |entry: &ListEntry| matches!(entry, ListEntry::ProjectHeader { .. });

        let section_start = entries
            .get(..current_position)?
            .iter()
            .rposition(is_header)
            .map_or(0, |header| header + 1);
        let section_end = entries
            .get(current_position + 1..)?
            .iter()
            .position(is_header)
            .map_or(entries.len(), |offset| current_position + 1 + offset);

        for (start, end) in [(section_start, section_end), (0, entries.len())] {
            let Some(before) = entries.get(start..current_position) else {
                continue;
            };
            let Some(after) = entries.get(current_position + 1..end) else {
                continue;
            };

            let Some(entry) = after
                .iter()
                .chain(before.iter().rev())
                .find_map(|entry| ActivatableEntry::from_list_entry(entry, cx))
            else {
                continue;
            };
            return Some(entry);
        }
        None
    }

    fn activate_entry(
        &mut self,
        entry: &ActivatableEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match entry {
            ActivatableEntry::Thread { metadata, .. } => {
                let Some(workspace) = self.find_workspace_in_current_window(cx, |workspace, cx| {
                    workspace_matches_thread(workspace, metadata, cx)
                }) else {
                    return false;
                };

                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.activate_workspace(&workspace, window, cx);
                Self::load_agent_thread_in_workspace(&workspace, metadata, true, None, window, cx);
                true
            }
            ActivatableEntry::Terminal {
                metadata,
                workspace,
            } => {
                let Some((metadata, workspace)) =
                    self.resolve_terminal_neighbor(metadata, workspace, cx)
                else {
                    return false;
                };
                self.activate_terminal_entry(metadata, workspace, false, window, cx);
                true
            }
        }
    }

    fn resolve_terminal_neighbor(
        &self,
        metadata: &TerminalThreadMetadata,
        captured_workspace: &ThreadEntryWorkspace,
        cx: &App,
    ) -> Option<(TerminalThreadMetadata, ThreadEntryWorkspace)> {
        let terminal_id = metadata.terminal_id;
        let store = TerminalThreadMetadataStore::global(cx).read(cx);
        if store.is_restore_blocked(terminal_id) {
            return None;
        }

        let owns_terminal = |workspace: &Entity<Workspace>, cx: &App| {
            let workspace = workspace.read(cx);
            same_terminal_remote_connection(
                workspace.project().read(cx).remote_connection_options(cx),
                metadata.remote_connection.as_ref(),
            ) && workspace.panel::<AgentPanel>(cx).is_some_and(|panel| {
                panel.read(cx).has_terminal(terminal_id)
                    || panel.read(cx).is_terminal_spawn_pending(terminal_id)
            })
        };
        if let Some(workspace) = self.find_workspace_in_current_window(cx, owns_terminal) {
            let saved = store.entry(terminal_id).unwrap_or(metadata);
            let workspace = ThreadEntryWorkspace::Open(workspace);
            return workspace
                .can_access_terminal(saved, cx)
                .then(|| (saved.clone(), workspace));
        }
        if self
            .find_workspace_across_windows(cx, owns_terminal)
            .is_some()
        {
            return None;
        }

        let saved = store.entry(terminal_id)?;
        if !captured_workspace.can_access_terminal(saved, cx) {
            return None;
        }
        match captured_workspace {
            // Metadata alone does not make a workspace still belong to this window.
            ThreadEntryWorkspace::Open(workspace) => {
                self.find_workspace_in_current_window(cx, |current, cx| {
                    current == workspace
                        && &workspace_path_list(current, cx) == saved.folder_paths()
                        && same_terminal_remote_connection(
                            current
                                .read(cx)
                                .project()
                                .read(cx)
                                .remote_connection_options(cx),
                            saved.remote_connection.as_ref(),
                        )
                })?;
            }
            ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            } => {
                let multi_workspace = self.multi_workspace.upgrade()?;
                if folder_paths != saved.folder_paths()
                    || !multi_workspace
                        .read(cx)
                        .project_group_keys()
                        .contains(project_group_key)
                {
                    return None;
                }
            }
        }
        Some((saved.clone(), captured_workspace.clone()))
    }

    fn activate_terminal_entry(
        &mut self,
        metadata: TerminalThreadMetadata,
        workspace: ThreadEntryWorkspace,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !workspace.can_access_terminal(&metadata, cx) {
            self.show_unknown_terminal_route(cx);
            return;
        }
        match workspace {
            ThreadEntryWorkspace::Open(workspace) => {
                self.activate_terminal_in_workspace(&workspace, metadata, retain, window, cx);
            }
            ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            } => {
                self.open_workspace_and_activate_terminal(
                    metadata,
                    folder_paths,
                    &project_group_key,
                    window,
                    cx,
                );
            }
        }
    }

    fn show_unknown_terminal_route(&self, cx: &mut App) {
        if let Some(workspace) = self.active_workspace(cx) {
            workspace.update(cx, |workspace, cx| {
                workspace.show_error(
                    "This saved terminal record does not identify its SSH connection. \
                     Select the connection in the remote project picker to reopen the project."
                        .to_owned(),
                    cx,
                );
            });
        }
    }

    fn load_agent_terminal_in_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        metadata: &TerminalThreadMetadata,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let restore_terminal = |agent_panel: Entity<AgentPanel>,
                                metadata: &TerminalThreadMetadata,
                                select: bool,
                                focus: bool,
                                workspace: Option<&Workspace>,
                                window: &mut Window,
                                cx: &mut App| {
            agent_panel.update(cx, |panel, cx| {
                panel.restore_terminal_with_select(
                    metadata.clone(),
                    select,
                    focus,
                    AgentThreadSource::Sidebar,
                    workspace,
                    window,
                    cx,
                );
            });
        };

        let mut existing_panel = None;
        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                existing_panel = Some(panel);
            }
        });

        if let Some(agent_panel) = existing_panel {
            restore_terminal(agent_panel.clone(), metadata, true, focus, None, window, cx);
            workspace.update(cx, |workspace, cx| {
                if focus {
                    // A pending restore focuses the terminal only if window focus has not moved.
                    workspace.focus_panel::<AgentPanel>(window, cx);
                } else {
                    workspace.reveal_panel::<AgentPanel>(window, cx);
                }
            });
            if focus {
                agent_panel.update(cx, |panel, cx| {
                    panel.refresh_sidebar_terminal_selection_focus_guard(
                        metadata.terminal_id,
                        window,
                        cx,
                    );
                });
            }
            return;
        }

        if focus {
            // Settle any deferred focus forwarding synchronously before capturing focus guard
            // so pending focus targets (such as a recently activated pane) do not move focus next frame.
            if self.focus_handle.is_focused(window) {
                self.focus_in(window, cx);
            }
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.resolve_direct_focus(window, cx);
            });
        }

        let workspace = workspace.downgrade();
        let metadata = metadata.clone();
        let active_entry = self.active_entry.clone();
        let focus_guard = focus.then(|| workspace::WindowFocusGuard::capture(window, cx));
        let mut async_window_cx = window.to_async(cx);
        cx.spawn(async move |sidebar, _cx| {
            let panel = AgentPanel::load(workspace.clone(), async_window_cx.clone()).await?;

            workspace.update_in(&mut async_window_cx, |workspace, window, cx| {
                let active_workspace = workspace.is_active_in_window();
                let select = !active_workspace
                    || (sidebar
                        .upgrade()
                        .is_some_and(|sidebar| sidebar.read(cx).active_entry == active_entry)
                        && focus_guard
                            .as_ref()
                            .is_none_or(|guard| !guard.has_focus_moved(window, cx)));
                let panel = workspace.panel::<AgentPanel>(cx).unwrap_or_else(|| {
                    workspace.add_panel(panel.clone(), window, cx);
                    panel.clone()
                });
                restore_terminal(
                    panel.clone(),
                    &metadata,
                    select,
                    select && focus && active_workspace,
                    Some(workspace),
                    window,
                    cx,
                );
                if select {
                    if focus && active_workspace {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                        panel.update(cx, |panel, cx| {
                            panel.refresh_sidebar_terminal_selection_focus_guard(
                                metadata.terminal_id,
                                window,
                                cx,
                            );
                        });
                    } else {
                        workspace.reveal_panel::<AgentPanel>(window, cx);
                    }
                }
            })?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn activate_terminal_in_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        metadata: TerminalThreadMetadata,
        retain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let terminal_id = metadata.terminal_id;
        self.record_terminal_access(terminal_id);
        self.active_entry = Some(ActiveEntry::Terminal {
            terminal_id,
            workspace: workspace.clone(),
        });

        multi_workspace.update(cx, |multi_workspace, cx| {
            if multi_workspace.workspace() != workspace {
                multi_workspace.activate(workspace.clone(), None, window, cx);
            }
            if retain {
                multi_workspace.retain_active_workspace(cx);
            }
        });

        self.load_agent_terminal_in_workspace(workspace, &metadata, true, window, cx);

        self.update_entries(cx);
    }

    fn open_workspace_and_activate_terminal(
        &mut self,
        metadata: TerminalThreadMetadata,
        folder_paths: PathList,
        project_group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let host = metadata.remote_connection.clone();
        let provisional_key = Some(project_group_key.clone());
        let modal_workspace = multi_workspace.read(cx).workspace().clone();
        let mut connection_modal_id = None;

        let open_task = multi_workspace.update(cx, |this, cx| {
            this.find_or_create_workspace(
                folder_paths,
                host,
                provisional_key,
                |options, window, cx| {
                    let (task, modal_id) = remote_connection::connect_with_modal_scoped(
                        &modal_workspace,
                        options,
                        window,
                        cx,
                    );
                    connection_modal_id = modal_id;
                    task
                },
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            if let Some(modal_id) = connection_modal_id {
                remote_connection::dismiss_owned_connection_modal(&modal_workspace, modal_id, cx);
            }
            let workspace = result?;
            this.update_in(cx, |this, window, cx| {
                this.activate_terminal_in_workspace(&workspace, metadata, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    #[cfg(test)]
    fn path_is_referenced_by_unarchived_threads_for_archive(
        thread_store: &ThreadMetadataStore,
        except_thread_id: Option<ThreadId>,
        path: &Path,
        remote_connection: Option<&RemoteConnectionOptions>,
        archive_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> bool {
        thread_store.path_is_referenced_by_unarchived_threads_matching(
            except_thread_id,
            path,
            remote_connection,
            |thread| {
                thread_worktree_archive::archive_root_owner_matches(
                    thread.remote_connection.as_ref(),
                    remote_connection,
                ) && Self::thread_blocks_worktree_archive(thread, archive_workspaces, cx)
            },
        )
    }

    #[cfg(test)]
    fn archive_workspaces(&self, cx: &App) -> Vec<Entity<Workspace>> {
        let multi_workspace = self.multi_workspace.upgrade();
        thread_worktree_archive::workspaces_for_archive(multi_workspace.as_ref(), cx)
    }

    #[cfg(test)]
    fn count_threads_blocking_worktree_archive(
        &self,
        path_list: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        cx: &App,
    ) -> usize {
        let archive_workspaces = self.archive_workspaces(cx);
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries_for_path(path_list, remote_connection)
            .filter(|thread| Some(thread.thread_id) != except_thread_id)
            .filter(|thread| {
                thread_worktree_archive::archive_root_owner_matches(
                    thread.remote_connection.as_ref(),
                    remote_connection,
                ) && Self::thread_blocks_worktree_archive(thread, &archive_workspaces, cx)
            })
            .count()
    }

    #[cfg(test)]
    fn archive_root_removal_allowed(
        root: &thread_worktree_archive::RootPlan,
        stage: thread_worktree_archive::RootRemovalStage,
        owners: &ArchiveRootOwners,
        cx: &App,
    ) -> bool {
        let mut workspaces = thread_worktree_archive::all_open_workspaces(cx);
        for workspace in &owners.detached_workspaces {
            if !workspaces.contains(workspace) {
                workspaces.push(workspace.clone());
            }
        }
        let path = &root.root_path;
        let remote = root.remote_connection.as_ref();
        let thread_store = ThreadMetadataStore::global(cx);
        if Self::path_is_referenced_by_unarchived_threads_for_archive(
            thread_store.read(cx),
            owners.thread,
            path,
            remote,
            &workspaces,
            cx,
        ) || path_is_referenced_by_terminal_for_archive(
            path,
            remote,
            owners.terminal,
            &workspaces,
            cx,
        ) {
            return false;
        }

        let has_unplanned_root = workspaces.iter().any(|workspace| {
            let project = workspace.read(cx).project();
            let data = project.read(cx);
            thread_worktree_archive::archive_root_owner_matches(
                data.remote_connection_options(cx),
                remote,
            ) && data.has_worktree_at_or_below(
                path,
                |id| {
                    matches!(stage, thread_worktree_archive::RootRemovalStage::Detach)
                        && root.affected_projects.iter().any(|affected| {
                            affected.project == *project && affected.worktree_id == id
                        })
                },
                cx,
            )
        });
        if has_unplanned_root {
            return false;
        }

        match stage {
            thread_worktree_archive::RootRemovalStage::Detach => {
                thread_worktree_archive::build_root_plan(path, remote, &workspaces, cx)
                    .is_some_and(|current| root.matches_target(&current))
            }
            thread_worktree_archive::RootRemovalStage::Delete => true,
        }
    }

    #[cfg(test)]
    fn linked_worktree_workspace_to_remove(
        &self,
        folder_paths: &PathList,
        remote_connection: Option<&RemoteConnectionOptions>,
        except_thread_id: Option<ThreadId>,
        except_terminal_id: Option<TerminalId>,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        if folder_paths.is_empty() {
            return None;
        }

        let remaining = self.count_threads_blocking_worktree_archive(
            folder_paths,
            remote_connection,
            except_thread_id,
            cx,
        );

        if remaining > 0 {
            return None;
        }

        let multi_workspace = self.multi_workspace.upgrade()?;
        let workspace =
            multi_workspace
                .read(cx)
                .workspace_for_paths(folder_paths, remote_connection, cx)?;

        let project = workspace.read(cx).project();
        if !thread_worktree_archive::same_archive_route(
            project.read(cx).remote_connection_options(cx),
            remote_connection,
        ) || workspace_has_terminal_except(&workspace, except_terminal_id, cx)
        {
            return None;
        }

        if !roots_to_archive.is_empty() {
            let archived_worktrees = Self::archived_worktree_ids(project, roots_to_archive);
            let mut visible_worktrees = project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .peekable();
            let all_archived = visible_worktrees.peek().is_some()
                && visible_worktrees.all(|id| archived_worktrees.contains(&id));
            return all_archived.then_some(workspace);
        }

        let group_key = workspace.read(cx).project_group_key(cx);
        (group_key.path_list() != folder_paths).then_some(workspace)
    }

    #[cfg(test)]
    fn delete_empty_drafts_for_archive_roots(
        &self,
        roots: &[thread_worktree_archive::RootPlan],
        cx: &mut Context<Self>,
    ) {
        self.delete_empty_drafts_for_archive_targets(
            roots
                .iter()
                .map(|root| (root.root_path.as_path(), root.remote_connection.as_ref())),
            cx,
        );
    }

    #[cfg(test)]
    fn delete_empty_drafts_for_archive_targets<'a>(
        &self,
        targets: impl IntoIterator<Item = (&'a Path, Option<&'a RemoteConnectionOptions>)>,
        cx: &mut Context<Self>,
    ) {
        let targets = targets.into_iter().collect::<Vec<_>>();
        if targets.is_empty() {
            return;
        }

        let archive_workspaces = self.archive_workspaces(cx);
        let draft_thread_ids = ThreadMetadataStore::global(cx)
            .read(cx)
            .unarchived_draft_ids_matching(|thread| {
                targets.iter().any(|(path, remote_connection)| {
                    thread_worktree_archive::same_archive_route(
                        thread.remote_connection.as_ref(),
                        *remote_connection,
                    ) && thread.references_folder_path(path)
                }) && !Self::thread_blocks_worktree_archive(thread, &archive_workspaces, cx)
            });
        if draft_thread_ids.is_empty() {
            return;
        }

        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.delete_all(draft_thread_ids, cx);
        });
    }

    #[cfg(test)]
    fn thread_blocks_worktree_archive(
        thread: &ThreadMetadata,
        archive_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> bool {
        if !thread.is_draft() {
            return true;
        }

        agent_ui::draft_prompt_store::draft_has_user_content(
            thread.thread_id,
            archive_workspaces,
            cx,
        )
    }

    fn close_terminal(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !workspace.can_access_terminal(metadata, cx) {
            let store = TerminalThreadMetadataStore::global(cx).read(cx);
            let can_forget = store.entry(metadata.terminal_id).is_some_and(|saved| {
                saved == metadata
                    && store.can_forget_unlocated_terminal(metadata.terminal_id)
                    && !Self::terminal_is_live(&self.workspace_stores(cx), metadata.terminal_id, cx)
            });
            if can_forget {
                self.forget_terminal_record(metadata.clone(), window, cx);
            } else {
                self.show_unknown_terminal_route(cx);
            }
            return;
        }
        let was_active = self.is_active_terminal_entry(metadata.terminal_id, workspace, cx);
        self.finish_close_terminal(metadata, workspace, was_active, window, cx);
    }

    /// Reconstruct the saved execution context without opening or activating
    /// a workspace (which could restore unrelated buffers and terminal threads).
    fn prepare_closed_terminal_project(
        &self,
        metadata: &TerminalThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<Entity<project::Project>>> {
        let multi_workspace = self.multi_workspace.clone();
        let connection_options = metadata.remote_connection.clone();
        let terminal_id = metadata.terminal_id;
        let store = TerminalThreadMetadataStore::try_global(cx);
        #[cfg(test)]
        let inherited_fake = self
            .find_project_for_remote_connection(connection_options.as_ref(), cx)
            .and_then(|project| project.read(cx).fake_shpool());
        let paths = metadata
            .folder_paths()
            .ordered_paths()
            .cloned()
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |_, cx| {
            let (modal_workspace, app_state) = gpui::AsyncApp::update(cx, |cx| {
                let multi_workspace = multi_workspace
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("terminal window is no longer available"))?;
                let workspace = multi_workspace.read(cx).workspace().clone();
                let app_state = workspace.read(cx).app_state().clone();
                anyhow::Ok((workspace, app_state))
            })?;
            let remote = if let Some(options) = connection_options {
                let (connect, modal_id) = cx.update(|window, cx| {
                    remote_connection::connect_with_modal_scoped(
                        &modal_workspace,
                        options,
                        window,
                        cx,
                    )
                })?;
                let result = connect.await;
                if let Some(modal_id) = modal_id {
                    remote_connection::dismiss_owned_connection_modal(&modal_workspace, modal_id, cx);
                }
                Some(
                    result?.ok_or_else(|| anyhow::anyhow!("saved terminal connection was cancelled"))?,
                )
            } else {
                None
            };
            let project = gpui::AsyncApp::update(cx, |cx| match remote {
                Some(remote) => project::Project::remote(
                    remote,
                    app_state.client.clone(),
                    app_state.managed_resources.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                ),
                None => project::Project::local(
                    app_state.client.clone(),
                    app_state.managed_resources.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    None,
                    project::LocalProjectFlags::default(),
                    cx,
                ),
            });
            #[cfg(test)]
            if let Some(fake) = inherited_fake {
                project.update(cx, |project, _| {
                    if project.fake_shpool().is_none() {
                        project.set_fake_shpool(fake);
                    }
                });
            }
            if let Some(store) = store {
                store.read_with(cx, |store, _| store.reload_task()).await;
                if store.read_with(cx, |store, _| store.has_saved_shpool_locator(terminal_id)) {
                    return Ok(project);
                }
            }
            // Only legacy entries need project settings to locate the daemon.
            for path in paths {
                let load = project.update(cx, |project, cx| {
                    project.find_or_create_worktree(path.as_path(), true, cx)
                });
                let (worktree, _) = load.await?;
                // Remote AddWorktree returns before its initial snapshot is
                // delivered. Use the existing scan barrier before inspecting it.
                if worktree.read_with(cx, |worktree, _| worktree.is_remote()) {
                    worktree
                        .update(cx, |worktree, _| worktree.wait_for_snapshot(1))
                        .await?;
                }
                // The loaded model, rather than a pre-load existence query,
                // must provide a directory for root-scoped terminal settings.
                anyhow::ensure!(
                    worktree.read_with(cx, |worktree, _| worktree.root_dir().is_some()),
                    "saved terminal root is unavailable or not a directory: {}",
                    path.display(),
                );
            }
            anyhow::Ok(project)
        })
    }

    fn terminal_owners(
        metadata: &TerminalThreadMetadata,
        stores: &[Entity<workspace::WorkspaceStore>],
        cx: &App,
    ) -> Vec<(gpui::AnyWindowHandle, Entity<Workspace>, Entity<AgentPanel>)> {
        let mut owners = Vec::new();
        for (window, workspace) in Self::registered_workspaces(stores, cx) {
            let state = workspace.read(cx);
            if !same_terminal_remote_connection(
                state.project().read(cx).remote_connection_options(cx),
                metadata.remote_connection.as_ref(),
            ) {
                continue;
            }
            let Some(panel) = state.panel::<AgentPanel>(cx) else {
                continue;
            };
            if panel.read(cx).has_terminal(metadata.terminal_id)
                || panel
                    .read(cx)
                    .is_terminal_spawn_pending(metadata.terminal_id)
            {
                owners.push((window, workspace, panel));
            }
        }
        owners
    }

    /// Choose the project that issues a shpool kill. A workspace whose remote
    /// client is reconnecting or has lost its server cannot build the command
    /// ("no remote connection"). A known saved route permits fallback to another
    /// workspace on that route; a legacy record may only use its existing owner.
    fn terminal_kill_project(
        metadata: &TerminalThreadMetadata,
        stores: &[Entity<workspace::WorkspaceStore>],
        preferred: &Entity<project::Project>,
        cx: &App,
    ) -> Entity<project::Project> {
        let is_connected = |project: &Entity<project::Project>| {
            project
                .read(cx)
                .remote_client()
                .is_none_or(|client| client.read(cx).remote_connection().is_some())
        };
        if is_connected(preferred)
            || !terminal_remote_route_is_known(metadata.remote_connection.as_ref())
        {
            return preferred.clone();
        }
        Self::registered_workspaces(stores, cx)
            .into_iter()
            .map(|(_, workspace)| workspace.read(cx).project().clone())
            .find(|project| {
                same_terminal_remote_connection(
                    project.read(cx).remote_connection_options(cx),
                    metadata.remote_connection.as_ref(),
                ) && is_connected(project)
            })
            .unwrap_or_else(|| preferred.clone())
    }

    fn close_terminal_with_other_owners(
        &mut self,
        metadata: &TerminalThreadMetadata,
        origin: gpui::WindowId,
        direct_workspace: &ThreadEntryWorkspace,
        cx: &mut Context<Self>,
    ) -> bool {
        let stores = self.workspace_stores(cx);
        let owners = Self::terminal_owners(metadata, &stores, cx);
        let Some((owner_window, workspace, _)) = owners.first() else {
            return false;
        };
        // Only the exact owner handled by the ordinary close path can bypass
        // coordination. Saved paths can classify an entry as closed or point
        // at another workspace even while this window still owns its terminal.
        if owners.len() == 1
            && owner_window.window_id() == origin
            && matches!(direct_workspace, ThreadEntryWorkspace::Open(direct) if direct == workspace)
        {
            return false;
        }
        // Any owner can issue the kill, but a workspace whose remote client is
        // reconnecting or has lost its server cannot build the command and fails
        // with "no remote connection". Prefer a usable connection to the same
        // host: another owner, or the workspace the entry was opened from.
        let direct_project = match direct_workspace {
            ThreadEntryWorkspace::Open(direct) => Some(direct.read(cx).project().clone()),
            ThreadEntryWorkspace::Closed { .. } => None,
        }
        .filter(|project| {
            same_terminal_remote_connection(
                project.read(cx).remote_connection_options(cx),
                metadata.remote_connection.as_ref(),
            )
        });
        let project = owners
            .iter()
            .map(|(_, workspace, _)| workspace.read(cx).project().clone())
            .chain(direct_project)
            .find(|project| {
                project
                    .read(cx)
                    .remote_client()
                    .is_none_or(|client| client.read(cx).remote_connection().is_some())
            })
            .unwrap_or_else(|| workspace.read(cx).project().clone());
        let metadata = metadata.clone();
        let id = metadata.terminal_id;
        cx.spawn(async move |this, cx| {
            if !cx.update(|cx| begin_terminal_close(id, cx)) {
                return;
            }
            let result = async {
                // The global intent blocks new restorations. Every startup
                // already in flight must settle before the shared session ends.
                let owners = cx.update(|cx| Self::terminal_owners(&metadata, &stores, cx));
                let mut may_exist = owners.is_empty();
                for (window, _, panel) in &owners {
                    let pending = panel.update(cx, |panel, cx| {
                        panel.wait_for_terminal_spawn(id, window.window_id(), cx)
                    });
                    may_exist |= pending.await?;
                }
                if may_exist {
                    cx.update(|cx| {
                        let mut expected = TerminalThreadMetadataStore::try_global(cx)
                            .and_then(|store| {
                                store
                                    .read(cx)
                                    .entry(id)
                                    .and_then(|metadata| metadata.shpool_context.clone())
                            })
                            .or_else(|| metadata.shpool_context.clone());
                        for (_, workspace, _) in Self::terminal_owners(&metadata, &stores, cx) {
                            let owner_project = workspace.read(cx).project();
                            if let Some(context) = owner_project
                                .read(cx)
                                .persistent_terminal_context(&id.session_name())
                            {
                                anyhow::ensure!(
                                    expected
                                        .as_ref()
                                        .is_none_or(|expected| expected.same_daemon(context)),
                                    "terminal owners refer to different shpool daemons"
                                );
                                if expected.is_none() {
                                    expected = Some(context.clone());
                                }
                            }
                        }
                        anyhow::Ok(())
                    })?;
                    let kill = cx.update(|cx| {
                        let project = Self::terminal_kill_project(&metadata, &stores, &project, cx);
                        AgentPanel::kill_terminal_session(project, id, cx)
                    });
                    kill.await?;
                }
                cx.update(|cx| {
                    // Re-read after waiting: a workspace may have moved to a
                    // different window. Remove only this terminal's views, not
                    // their workspaces, buffers or worktree directories.
                    for (window, _, panel) in Self::terminal_owners(&metadata, &stores, cx) {
                        window
                            .update(cx, |_, window, cx| {
                                panel.update(cx, |panel, cx| {
                                    panel.close_terminal_after_session_kill(id, false, window, cx);
                                });
                            })
                            .log_err();
                    }
                    complete_terminal_close_metadata(id, true, cx);
                });
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                cx.update(|cx| complete_terminal_close_metadata(id, false, cx));
                log::error!("failed to close terminal {id} across owners: {error:#}");
                this.update(cx, |this, cx| this.show_terminal_close_error(id, cx))
                    .ok();
            }
        })
        .detach();
        true
    }

    fn finish_close_terminal(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        was_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.close_terminal_with_other_owners(
            metadata,
            window.window_handle().window_id(),
            workspace,
            cx,
        ) {
            return;
        }
        let project = match workspace {
            ThreadEntryWorkspace::Open(workspace) => Some(workspace.read(cx).project().clone()),
            ThreadEntryWorkspace::Closed { .. } => {
                self.find_project_for_terminal_context(metadata, cx)
            }
        };
        if let Some(project) = project {
            self.finish_close_terminal_with_project(
                metadata, workspace, project, was_active, window, cx,
            );
            return;
        }
        let prepare = self.prepare_closed_terminal_project(metadata, window, cx);
        let metadata = metadata.clone();
        let workspace = workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let project = match prepare.await {
                Ok(project) => project,
                Err(error) => {
                    log::error!(
                        "failed to prepare saved terminal {} for close: {error:#}",
                        metadata.terminal_id
                    );
                    this.update(cx, |this, cx| {
                        this.show_terminal_close_error(metadata.terminal_id, cx)
                    })
                    .ok();
                    return anyhow::Ok(());
                }
            };
            this.update_in(cx, |this, window, cx| {
                if this.close_terminal_with_other_owners(
                    &metadata,
                    window.window_handle().window_id(),
                    &workspace,
                    cx,
                ) {
                    return;
                }
                // Re-read live state after connection setup: activation may have
                // started the same terminal while authentication was pending.
                let live_workspace = this.find_workspace_in_current_window(cx, |workspace, cx| {
                    let workspace = workspace.read(cx);
                    same_terminal_remote_connection(
                        workspace.project().read(cx).remote_connection_options(cx),
                        metadata.remote_connection.as_ref(),
                    ) && workspace.panel::<AgentPanel>(cx).is_some_and(|panel| {
                        let panel = panel.read(cx);
                        panel.has_terminal(metadata.terminal_id)
                            || panel.is_terminal_spawn_pending(metadata.terminal_id)
                    })
                });
                let (workspace, project) = match live_workspace {
                    Some(workspace) => {
                        let project = workspace.read(cx).project().clone();
                        (ThreadEntryWorkspace::Open(workspace), project)
                    }
                    None => (workspace, project),
                };
                this.finish_close_terminal_with_project(
                    &metadata, &workspace, project, was_active, window, cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn finish_close_terminal_with_project(
        &mut self,
        metadata: &TerminalThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        project: Entity<project::Project>,
        was_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = metadata.terminal_id;
        let terminal_panel = match workspace {
            ThreadEntryWorkspace::Open(workspace) => workspace.read(cx).panel::<AgentPanel>(cx),
            ThreadEntryWorkspace::Closed { .. } => None,
        };
        let should_kill_persistent_session = terminal_panel
            .as_ref()
            .and_then(|panel| panel.read(cx).terminal_session_may_exist(terminal_id, cx))
            .unwrap_or(true);
        let close_window_id = window.window_handle().window_id();
        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Terminal(terminal)
                        if terminal.metadata.terminal_id == terminal_id
                )
            })
            .and_then(|position| self.neighboring_activatable_entry(position, cx));

        let stores = self.workspace_stores(cx);
        let metadata = metadata.clone();
        let workspace = workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            if this.update(cx, |this, cx| {
                this.close_terminal_with_other_owners(&metadata, close_window_id, &workspace, cx)
            })? || !gpui::AsyncApp::update(cx, |cx| begin_terminal_close(terminal_id, cx))
            {
                return anyhow::Ok(());
            }
            let should_kill = if let Some(panel) = terminal_panel {
                let pending = panel.update(cx, |panel, cx| {
                    panel.wait_for_terminal_spawn(terminal_id, close_window_id, cx)
                });
                match pending.await {
                    Ok(may_exist) => may_exist,
                    Err(error) => {
                        gpui::AsyncApp::update(cx, |cx| {
                            complete_terminal_close_metadata(terminal_id, false, cx)
                        });
                        return Err(error);
                    }
                }
            } else {
                should_kill_persistent_session
            };
            let result = if should_kill {
                let kill = gpui::AsyncApp::update(cx, |cx| {
                    let project = Self::terminal_kill_project(&metadata, &stores, &project, cx);
                    AgentPanel::kill_terminal_session(project, terminal_id, cx)
                });
                kill.await
            } else {
                Ok(())
            };
            gpui::AsyncApp::update(cx, |cx| {
                complete_terminal_close_metadata(terminal_id, result.is_ok(), cx)
            });
            if let Err(error) = result {
                log::error!(
                    "failed to kill persistent terminal session for terminal {terminal_id}: {error:#}"
                );
                this.update(cx, |this, cx| this.show_terminal_close_error(terminal_id, cx))?;
                return Err(error);
            }
            this.update_in(cx, |this, window, cx| {
                if metadata.main_worktree_paths() != metadata.folder_paths() {
                    this.show_terminal_cleanup_skipped(cx);
                }
                let is_active =
                    was_active && this.is_active_terminal_entry(terminal_id, &workspace, cx);
                this.close_terminal_entry(
                    terminal_id,
                    &workspace,
                    neighbor.as_ref(),
                    is_active,
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn find_project_for_terminal_context(
        &self,
        metadata: &TerminalThreadMetadata,
        cx: &App,
    ) -> Option<Entity<project::Project>> {
        self.find_workspace_in_current_window(cx, |workspace, cx| {
            let project = workspace.read(cx).project().read(cx);
            same_terminal_remote_connection(
                project.remote_connection_options(cx),
                metadata.remote_connection.as_ref(),
            ) && project
                .worktree_paths(cx)
                .folder_path_list()
                .ordered_paths()
                .eq(metadata.folder_paths().ordered_paths())
        })
        .map(|workspace| workspace.read(cx).project().clone())
    }

    #[cfg(test)]
    fn find_project_for_remote_connection(
        &self,
        remote_connection: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<project::Project>> {
        self.find_workspace_in_current_window(cx, |workspace, cx| {
            same_terminal_remote_connection(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
                remote_connection,
            )
        })
        .map(|workspace| workspace.read(cx).project().clone())
    }

    fn show_terminal_cleanup_skipped(&self, cx: &mut App) {
        self.show_worktree_archive_status(
            "Terminal session stopped; linked worktrees were kept",
            cx,
        );
    }

    fn show_worktree_archive_status(&self, message: &'static str, cx: &mut App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        workspace.update(cx, |workspace, cx| {
            struct WorktreeArchiveStatusToast;
            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<WorktreeArchiveStatusToast>(),
                    message,
                )
                .autohide(),
                cx,
            );
        });
    }

    fn show_terminal_close_error(&self, terminal_id: TerminalId, cx: &mut App) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        workspace.update(cx, |workspace, cx| {
            struct CloseTerminalErrorToast;
            workspace.show_toast(
                Toast::new(
                    NotificationId::unique::<CloseTerminalErrorToast>(),
                    format!(
                        "Failed to stop terminal session {terminal_id}; close it again to retry"
                    ),
                )
                .autohide(),
                cx,
            );
        });
    }

    fn is_active_terminal_entry(
        &self,
        terminal_id: TerminalId,
        workspace: &ThreadEntryWorkspace,
        cx: &App,
    ) -> bool {
        self.active_entry.as_ref().is_some_and(|entry| {
            entry.is_active_terminal(terminal_id)
                && matches!(
                    workspace,
                    ThreadEntryWorkspace::Open(workspace)
                        if workspace == entry.workspace()
                            && self.active_workspace(cx).as_ref() == Some(workspace)
                            && workspace
                                .read(cx)
                                .panel::<AgentPanel>(cx)
                                .is_some_and(|panel| {
                                    panel.read(cx).active_terminal_id() == Some(terminal_id)
                                })
                )
        })
    }

    fn close_terminal_entry(
        &mut self,
        terminal_id: TerminalId,
        workspace: &ThreadEntryWorkspace,
        neighbor: Option<&ActivatableEntry>,
        is_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let neighbor = neighbor.and_then(|entry| match entry {
            ActivatableEntry::Thread { metadata } => ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(metadata.thread_id)
                .filter(|thread| !thread.archived)
                .map(|_| entry.clone()),
            ActivatableEntry::Terminal {
                metadata,
                workspace,
            } => self
                .resolve_terminal_neighbor(metadata, workspace, cx)
                .map(|(metadata, workspace)| ActivatableEntry::Terminal {
                    metadata,
                    workspace,
                }),
        });
        let defer_draft_activation = is_active && neighbor.is_some();

        let mut removed_empty_group = false;
        let group_key = self.group_key_for_entry_workspace(workspace, cx);
        if Self::in_agent_panel(cx)
            && let Some(group_key) = group_key.as_ref()
            && !self.project_group_has_non_empty_sessions_excluding(
                group_key,
                Some(terminal_id),
                cx,
            )
        {
            if let ThreadEntryWorkspace::Open(workspace) = workspace
                && let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx)
            {
                panel.update(cx, |panel, cx| {
                    panel.close_terminal_after_session_kill(terminal_id, false, window, cx);
                });
            }
            if is_active {
                self.active_entry = None;
                let _ = neighbor
                    .as_ref()
                    .is_some_and(|neighbor| self.activate_entry(neighbor, window, cx));
            }
            removed_empty_group = self.maybe_remove_empty_project_group_in_agent_panel_excluding(
                group_key,
                Some(terminal_id),
                window,
                cx,
            );
            if removed_empty_group {
                self.update_entries(cx);
                return;
            }
        }

        if let ThreadEntryWorkspace::Open(workspace) = workspace
            && let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx)
        {
            panel.update(cx, |panel, cx| {
                panel.close_terminal_after_session_kill(
                    terminal_id,
                    !defer_draft_activation,
                    window,
                    cx,
                );
            });
        }

        if is_active {
            self.active_entry = None;
            if neighbor
                .as_ref()
                .is_some_and(|neighbor| self.activate_entry(neighbor, window, cx))
            {
                return;
            }
            if defer_draft_activation && let ThreadEntryWorkspace::Open(workspace) = workspace {
                workspace.update(cx, |workspace, cx| {
                    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                        panel.update(cx, |panel, cx| {
                            panel.activate_draft(false, AgentThreadSource::AgentPanel, window, cx);
                        });
                    }
                });
            }
            self.sync_active_entry_from_active_workspace(cx);
        }
        let _ = removed_empty_group;
        self.update_entries(cx);
    }

    #[cfg(test)]
    fn plan_archived_worktree_cleanup(
        &self,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
        workspaces_to_remove: &mut Vec<Entity<Workspace>>,
        cx: &App,
    ) -> Vec<(Entity<Workspace>, Vec<WorktreeId>)> {
        if roots_to_archive.is_empty() {
            return Vec::new();
        }

        let mut mixed_workspaces: Vec<(Entity<Workspace>, Vec<WorktreeId>)> = Vec::new();

        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            let all_workspaces: Vec<_> = multi_workspace.read(cx).workspaces().cloned().collect();

            for workspace in all_workspaces {
                if workspaces_to_remove.contains(&workspace) {
                    continue;
                }

                let project = workspace.read(cx).project();
                let archived_worktrees = Self::archived_worktree_ids(project, roots_to_archive);
                if archived_worktrees.is_empty() {
                    continue;
                }

                let visible_worktrees: Vec<_> = project
                    .read(cx)
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).id())
                    .collect();

                let archived_worktree_ids: Vec<WorktreeId> = visible_worktrees
                    .iter()
                    .copied()
                    .filter(|id| archived_worktrees.contains(id))
                    .collect();

                if archived_worktree_ids.is_empty() {
                    continue;
                }

                if visible_worktrees.len() == archived_worktree_ids.len()
                    && !workspace_has_live_terminal_except(&workspace, None, cx)
                {
                    workspaces_to_remove.push(workspace);
                } else {
                    mixed_workspaces.push((workspace, archived_worktree_ids));
                }
            }
        }

        mixed_workspaces
    }

    #[cfg(test)]
    fn archived_worktree_ids(
        project: &Entity<project::Project>,
        roots_to_archive: &[thread_worktree_archive::RootPlan],
    ) -> HashSet<WorktreeId> {
        roots_to_archive
            .iter()
            .flat_map(|root| &root.affected_projects)
            .filter(|affected| &affected.project == project)
            .map(|affected| affected.worktree_id)
            .collect()
    }

    fn archive_thread(
        &mut self,
        session_id: &acp::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (metadata, thread_entry) = self.thread_to_archive(session_id, cx);
        self.archive_thread_keep_worktrees(session_id, metadata, thread_entry, window, cx);
    }

    fn thread_to_archive(
        &self,
        session_id: &acp::SessionId,
        cx: &App,
    ) -> (Option<ThreadMetadata>, Option<Arc<ThreadEntry>>) {
        let metadata = ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(session_id)
            .cloned();
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_entry = self.contents.entries.iter().find_map(|entry| match entry {
            ListEntry::Thread(thread) => metadata_thread_id
                .map_or_else(
                    || thread.metadata.session_id.as_ref() == Some(session_id),
                    |thread_id| thread.metadata.thread_id == thread_id,
                )
                .then(|| thread.clone()),
            _ => None,
        });
        (metadata, thread_entry)
    }

    fn archive_thread_keep_worktrees(
        &mut self,
        session_id: &acp::SessionId,
        metadata: Option<ThreadMetadata>,
        thread_entry: Option<Arc<ThreadEntry>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let metadata_thread_id = metadata.as_ref().map(|metadata| metadata.thread_id);
        let thread_id = metadata_thread_id.or_else(|| {
            thread_entry
                .as_ref()
                .map(|thread| thread.metadata.thread_id)
        });
        let active_workspace = thread_id.and_then(|thread_id| {
            self.active_entry.as_ref().and_then(|entry| {
                if entry.is_active_thread(&thread_id) {
                    Some(entry.workspace().clone())
                } else {
                    None
                }
            })
        });
        let thread_folder_paths = metadata
            .as_ref()
            .map(|metadata| metadata.folder_paths().clone())
            .or_else(|| {
                thread_entry
                    .as_ref()
                    .map(|thread| thread.metadata.folder_paths().clone())
            })
            .or_else(|| {
                active_workspace
                    .as_ref()
                    .map(|workspace| PathList::new(&workspace.read(cx).root_paths(cx)))
            });

        let current_pos = self.contents.entries.iter().position(|entry| match entry {
            ListEntry::Thread(thread) => thread_id.map_or_else(
                || thread.metadata.session_id.as_ref() == Some(session_id),
                |tid| thread.metadata.thread_id == tid,
            ),
            _ => false,
        });
        let neighbor =
            current_pos.and_then(|position| self.neighboring_activatable_entry(position, cx));

        // The saved thread can reopen the live checkout at its original path.
        let archive_metadata = metadata
            .as_ref()
            .or_else(|| thread_entry.as_ref().map(|entry| &entry.metadata));
        let remote = archive_metadata.and_then(|metadata| metadata.remote_connection.as_ref());
        self.archive_and_activate(
            thread_id,
            neighbor.as_ref(),
            thread_folder_paths.as_ref(),
            remote,
            window,
            cx,
        );
        if archive_metadata
            .is_some_and(|metadata| metadata.main_worktree_paths() != metadata.folder_paths())
        {
            self.show_worktree_archive_status("Thread archived; linked worktrees were kept", cx);
        }
    }

    /// Archive a thread and activate the nearest neighbor or a draft.
    ///
    /// When activating a neighbor or clearing the active panel, the workspace
    /// remains open so the archived thread can later reopen its original
    /// checkout path.
    fn archive_and_activate(
        &mut self,
        thread_id: Option<agent_ui::ThreadId>,
        neighbor: Option<&ActivatableEntry>,
        thread_folder_paths: Option<&PathList>,
        thread_remote_connection: Option<&RemoteConnectionOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_id) = thread_id {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.archive(thread_id, None, cx);
            });
        }

        let is_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| thread_id.is_some_and(|tid| entry.is_active_thread(&tid)));

        if is_active {
            self.active_entry = None;
        }

        let archived_group_key = thread_id
            .and_then(|id| {
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .entry(id)
                    .map(|m| {
                        ProjectGroupKey::from_worktree_paths(
                            &m.worktree_paths,
                            m.remote_connection.clone(),
                        )
                    })
            })
            .or_else(|| {
                thread_folder_paths.map(|paths| {
                    ProjectGroupKey::new(thread_remote_connection.cloned(), paths.clone())
                })
            });

        if !is_active {
            // The user is looking at a different thread/draft. Clear the
            // archived thread from its workspace's panel so that switching
            // to that workspace later doesn't show a stale thread.
            if let Some(folder_paths) = thread_folder_paths {
                if let Some(workspace) =
                    self.workspace_for_thread_paths(folder_paths, thread_remote_connection, cx)
                {
                    if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                        let panel_shows_archived = panel
                            .read(cx)
                            .active_conversation_view()
                            .map(|cv| cv.read(cx).parent_id())
                            .is_some_and(|live_thread_id| {
                                thread_id.is_some_and(|id| id == live_thread_id)
                            });
                        if panel_shows_archived {
                            panel.update(cx, |panel, cx| {
                                panel.clear_base_view(window, cx);
                            });
                        }
                    }
                }
            }
            if let Some(group_key) = archived_group_key.as_ref() {
                self.maybe_remove_empty_project_group_in_agent_panel(group_key, window, cx);
            }
            return;
        }

        if let Some(group_key) = archived_group_key.as_ref()
            && Self::in_agent_panel(cx)
            && !self.project_group_has_non_empty_sessions(group_key, cx)
        {
            if let Some(neighbor) = neighbor {
                let _ = self.activate_entry(neighbor, window, cx);
            }
            self.maybe_remove_empty_project_group_in_agent_panel(group_key, window, cx);
            return;
        }

        if neighbor.is_some_and(|neighbor| self.activate_entry(neighbor, window, cx)) {
            return;
        }

        // No neighbor or its workspace isn't open — just clear the
        // panel so the group is left empty.
        if let Some(folder_paths) = thread_folder_paths {
            let workspace =
                self.workspace_for_thread_paths(folder_paths, thread_remote_connection, cx);
            if let Some(workspace) = workspace {
                if let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.clear_base_view(window, cx);
                    });
                }
            }
        }
    }

    #[cfg(test)]
    fn start_archive_worktree_task(
        &self,
        thread_id: ThreadId,
        roots: Vec<thread_worktree_archive::RootPlan>,
        detached_workspaces: Vec<Entity<Workspace>>,
        cx: &mut Context<Self>,
    ) -> Option<(Task<()>, async_channel::Sender<()>)> {
        if roots.is_empty() {
            return None;
        }

        self.delete_empty_drafts_for_archive_roots(&roots, cx);

        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
        let task = cx.spawn(async move |this, cx| {
            let owners = ArchiveRootOwners {
                thread: Some(thread_id),
                terminal: None,
                detached_workspaces,
            };
            match Self::archive_worktree_roots(roots, cancel_rx, owners, cx).await {
                Ok(outcome) => {
                    cx.update(|cx| {
                        ThreadMetadataStore::global(cx).update(cx, |store, _cx| {
                            store.cleanup_completed_archive(thread_id);
                        });
                    });
                    if let ArchiveWorktreeOutcome::Partial { error: Some(error) } = outcome {
                        log::error!(
                            "Worktree archive stopped after saving recovery checkpoints: {error:#}"
                        );
                        this.update(cx, |this, cx| {
                            this.show_worktree_archive_status(
                                "Worktree archive did not finish; recovery checkpoints were kept",
                                cx,
                            );
                        })
                        .ok();
                    }
                }
                Err(error) => {
                    log::error!("Failed to archive worktree: {error:#}");
                    cx.update(|cx| {
                        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                            store.unarchive(thread_id, cx);
                        });
                    });
                }
            }
        });

        Some((task, cancel_tx))
    }

    #[cfg(test)]
    fn start_detached_archive_worktree_task(
        &self,
        roots: Vec<thread_worktree_archive::RootPlan>,
        owners: ArchiveRootOwners,
        cx: &mut Context<Self>,
    ) {
        if roots.is_empty() {
            return;
        }

        self.delete_empty_drafts_for_archive_roots(&roots, cx);

        let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
        cx.spawn(async move |this, cx| {
            let terminal_cleanup = owners.terminal.is_some();
            let outcome = Self::archive_worktree_roots(roots, cancel_rx, owners, cx).await;
            drop(cancel_tx);
            match outcome {
                Ok(ArchiveWorktreeOutcome::Success | ArchiveWorktreeOutcome::Cancelled) => {}
                Ok(ArchiveWorktreeOutcome::Skipped { archived }) => {
                    this.update(cx, |this, cx| {
                        if !terminal_cleanup {
                            this.show_worktree_archive_status(
                                "Some linked worktrees were kept",
                                cx,
                            );
                        } else if archived == 0 {
                            this.show_terminal_cleanup_skipped(cx);
                        } else {
                            this.show_worktree_archive_status(
                                "Terminal session stopped; some worktrees were archived and others were kept",
                                cx,
                            );
                        }
                    }).ok();
                }
                Ok(ArchiveWorktreeOutcome::Partial { error }) => {
                    if let Some(error) = error {
                        log::error!("Worktree archive stopped after saving recovery checkpoints: {error:#}");
                    }
                    this.update(cx, |this, cx| {
                        this.show_worktree_archive_status(
                            "Worktree archive did not finish; recovery checkpoints were kept",
                            cx,
                        );
                    })
                    .ok();
                }
                Err(error) => {
                    log::error!("Failed to archive worktree after closing sidebar item: {error:#}");
                }
            }
        })
        .detach();
    }

    #[cfg(test)]
    async fn archive_worktree_roots(
        roots: Vec<thread_worktree_archive::RootPlan>,
        cancel_rx: async_channel::Receiver<()>,
        owners: ArchiveRootOwners,
        cx: &mut gpui::AsyncApp,
    ) -> anyhow::Result<ArchiveWorktreeOutcome> {
        let mut skipped = false;
        let mut archived = 0;
        let interrupted = |keep_checkpoint, error| match (keep_checkpoint, error) {
            (true, error) => Ok(ArchiveWorktreeOutcome::Partial { error }),
            (false, Some(error)) => Err(error),
            (false, None) => Ok(ArchiveWorktreeOutcome::Cancelled),
        };
        for root in roots {
            if cancel_rx.is_closed() {
                return interrupted(archived > 0, None);
            }
            if root.remote_connection.is_some() {
                skipped = true;
                continue;
            }

            let (id, checkpoint, thread_ids) =
                match thread_worktree_archive::persist_worktree_state(&root, cx).await {
                    Ok(thread_worktree_archive::PersistWorktreeStateOutcome::Archived {
                        archived_worktree_id,
                        checkpoint,
                        thread_ids,
                    }) => (archived_worktree_id, checkpoint, thread_ids),
                    Ok(thread_worktree_archive::PersistWorktreeStateOutcome::Kept) => {
                        skipped = true;
                        continue;
                    }
                    Err(error) => return interrupted(archived > 0, Some(error)),
                };

            if cancel_rx.is_closed() {
                thread_worktree_archive::rollback_persist(id, &root, cx).await;
                return interrupted(archived > 0, None);
            }

            let owners = owners.clone();
            let cancel_removal = cancel_rx.clone();
            let can_remove = move |root: &thread_worktree_archive::RootPlan, stage, cx: &App| {
                !cancel_removal.is_closed()
                    && thread_worktree_archive::archive_owners_are_current(root, &thread_ids, cx)
                    && Self::archive_root_removal_allowed(root, stage, &owners, cx)
            };
            match thread_worktree_archive::remove_root(&root, checkpoint, can_remove, cx).await {
                Ok(true) => archived += 1,
                Ok(false) => {
                    thread_worktree_archive::rollback_persist(id, &root, cx).await;
                    if cancel_rx.is_closed() {
                        return interrupted(archived > 0, None);
                    }
                    skipped = true;
                }
                Err(error) => {
                    let removal_uncertain = error.is::<WorktreeRemovalUncertain>();
                    if !removal_uncertain {
                        thread_worktree_archive::rollback_persist(id, &root, cx).await;
                    }
                    return interrupted(archived > 0 || removal_uncertain, Some(error));
                }
            }
        }

        Ok(if skipped {
            ArchiveWorktreeOutcome::Skipped { archived }
        } else {
            ArchiveWorktreeOutcome::Success
        })
    }

    fn activate_workspace(
        &self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |mw, cx| {
                mw.activate(workspace.clone(), None, window, cx);
            });
        }
    }

    fn archive_selected_thread(
        &mut self,
        _: &ArchiveSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        match self.contents.entries.get(ix) {
            Some(ListEntry::Thread(thread)) => {
                match thread.status {
                    AgentThreadStatus::Running
                    | AgentThreadStatus::WaitingForConfirmation
                    | AgentThreadStatus::Unconfirmed => {
                        return;
                    }
                    AgentThreadStatus::Completed | AgentThreadStatus::Error => {}
                }
                if thread.draft.is_some() {
                    let workspace = thread.workspace.clone();
                    let draft_id = thread.metadata.thread_id;
                    self.remove_draft(draft_id, &workspace, window, cx);
                } else if let Some(session_id) = thread.metadata.session_id.clone() {
                    self.archive_thread(&session_id, window, cx);
                }
            }
            Some(ListEntry::Terminal(terminal)) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.close_terminal(&metadata, &workspace, window, cx);
            }
            _ => {}
        }
    }

    fn rename_selected_thread(
        &mut self,
        _: &RenameSelectedThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.selection else {
            return;
        };
        let Some((target, title)) = self
            .contents
            .entries
            .get(ix)
            .and_then(RenameTarget::from_entry)
        else {
            return;
        };
        self.start_renaming_entry(ix, target, title, window, cx);
    }

    fn record_thread_access(&mut self, id: &ThreadId) {
        self.thread_last_accessed.insert(*id, Utc::now());
    }

    fn record_terminal_access(&mut self, id: TerminalId) {
        self.terminal_last_accessed.insert(id, Utc::now());
    }

    fn record_thread_interacted(&mut self, thread_id: &agent_ui::ThreadId, cx: &mut App) {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, cx| {
            store.update_interacted_at(thread_id, Utc::now(), cx);
        })
    }

    fn thread_display_time(metadata: &ThreadMetadata) -> DateTime<Utc> {
        metadata.interacted_at.unwrap_or(metadata.updated_at)
    }

    fn push_entries_by_display_time(
        entries: &mut Vec<ListEntry>,
        terminals: Vec<TerminalEntry>,
        threads: Vec<Arc<ThreadEntry>>,
        current_session_ids: &mut HashSet<acp::SessionId>,
        current_thread_ids: &mut HashSet<agent_ui::ThreadId>,
    ) {
        fn display_time(entry: &ListEntry) -> DateTime<Utc> {
            match entry {
                ListEntry::Thread(thread) if thread.draft == Some(DraftKind::Empty) => {
                    DateTime::<Utc>::MAX_UTC
                }
                ListEntry::Thread(thread) => Sidebar::thread_display_time(&thread.metadata),
                ListEntry::Terminal(terminal) => terminal.metadata.created_at,
                ListEntry::ProjectHeader { .. } => unreachable!(),
            }
        }

        let row_entries = terminals
            .into_iter()
            .map(ListEntry::Terminal)
            .chain(threads.into_iter().map(ListEntry::Thread))
            .sorted_by_key(|right| std::cmp::Reverse(display_time(right)));

        for entry in row_entries {
            if let ListEntry::Thread(thread) = &entry {
                if let Some(session_id) = &thread.metadata.session_id {
                    current_session_ids.insert(session_id.clone());
                }
                current_thread_ids.insert(thread.metadata.thread_id);
            }
            entries.push(entry);
        }
    }

    /// The sort order used by the ctrl-tab switcher
    fn switcher_entry_cmp(
        &self,
        left: &ThreadSwitcherEntry,
        right: &ThreadSwitcherEntry,
    ) -> Ordering {
        let sort_time = |entry: &ThreadSwitcherEntry| match entry {
            ThreadSwitcherEntry::Thread(entry) => self
                .thread_last_accessed
                .get(&entry.metadata.thread_id)
                .copied()
                .or(entry.metadata.interacted_at)
                .unwrap_or(entry.metadata.updated_at),
            ThreadSwitcherEntry::Terminal(entry) => self
                .terminal_last_accessed
                .get(&entry.metadata.terminal_id)
                .copied()
                .unwrap_or(entry.metadata.created_at),
        };

        // .reverse() = most recent first
        sort_time(left).cmp(&sort_time(right)).reverse()
    }

    fn mru_entries_for_switcher(&self, cx: &App) -> Vec<ThreadSwitcherEntry> {
        let mut current_header_label: Option<SharedString> = None;
        let mut current_header_key: Option<ProjectGroupKey> = None;
        let mut entries: Vec<ThreadSwitcherEntry> = self
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::ProjectHeader { label, key, .. } => {
                    current_header_label = Some(label.clone());
                    current_header_key = Some(key.clone());
                    None
                }
                ListEntry::Thread(thread) => {
                    if thread.draft == Some(DraftKind::Empty) {
                        return None;
                    }
                    if let ThreadEntryWorkspace::Closed { .. } = &thread.workspace {
                        let key = current_header_key.as_ref()?;
                        let multi_workspace = self.multi_workspace.upgrade()?;
                        multi_workspace
                            .read(cx)
                            .workspaces_for_project_group(key, cx)
                            .next()?;
                    }
                    let workspace = thread.workspace.clone();
                    let notified = self.contents.is_thread_notified(&thread.metadata.thread_id);
                    let timestamp: SharedString =
                        format_history_entry_timestamp(Self::thread_display_time(&thread.metadata))
                            .into();
                    Some(ThreadSwitcherEntry::Thread(ThreadSwitcherThreadEntry {
                        title: thread.metadata.display_title(),
                        icon: thread.icon,
                        icon_from_external_svg: thread.icon_from_external_svg.clone(),
                        status: thread.status,
                        metadata: thread.metadata.clone(),
                        workspace,
                        project_name: current_header_label.clone(),
                        worktrees: thread
                            .worktrees
                            .iter()
                            .cloned()
                            .map(|mut wt| {
                                wt.highlight_positions = Vec::new();
                                wt
                            })
                            .collect(),
                        diff_stats: thread.diff_stats,
                        is_draft: thread.draft.is_some(),
                        is_title_generating: thread.is_title_generating,
                        notified,
                        timestamp,
                    }))
                }
                ListEntry::Terminal(terminal) => {
                    if !terminal
                        .workspace
                        .can_access_terminal(&terminal.metadata, cx)
                    {
                        return None;
                    }
                    let timestamp: SharedString =
                        format_history_entry_timestamp(terminal.metadata.created_at).into();
                    Some(ThreadSwitcherEntry::Terminal(ThreadSwitcherTerminalEntry {
                        metadata: terminal.metadata.clone(),
                        workspace: terminal.workspace.clone(),
                        project_name: current_header_label.clone(),
                        worktrees: terminal
                            .worktrees
                            .iter()
                            .cloned()
                            .map(|mut wt| {
                                wt.highlight_positions = Vec::new();
                                wt
                            })
                            .collect(),
                        notified: self
                            .contents
                            .is_terminal_notified(terminal.metadata.terminal_id),
                        timestamp,
                    }))
                }
            })
            .collect();

        entries.sort_by(|a, b| self.switcher_entry_cmp(a, b));

        entries
    }

    fn dismiss_thread_switcher(&mut self, cx: &mut Context<Self>) {
        self.thread_switcher = None;
        self._thread_switcher_subscriptions.clear();
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(None, cx);
            });
        }
    }

    fn on_toggle_thread_switcher(
        &mut self,
        action: &ToggleThreadSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(action.select_last, window, cx);
    }

    fn preview_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Thread {
                        thread_id: metadata.thread_id,
                        session_id: metadata.session_id.clone(),
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    Self::load_agent_thread_in_workspace(
                        workspace, metadata, false, None, window, cx,
                    );
                }
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                if let ThreadEntryWorkspace::Open(workspace) = workspace {
                    if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        });
                    }
                    self.active_entry = Some(ActiveEntry::Terminal {
                        terminal_id: metadata.terminal_id,
                        workspace: workspace.clone(),
                    });
                    self.update_entries(cx);
                    self.load_agent_terminal_in_workspace(workspace, metadata, false, window, cx);
                }
            }
        }
    }

    fn confirm_switcher_selection(
        &mut self,
        selection: &ThreadSwitcherSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match selection {
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace: ThreadEntryWorkspace::Open(workspace),
            } => {
                if let Some(multi_workspace) = self.multi_workspace.upgrade() {
                    multi_workspace.update(cx, |multi_workspace, cx| {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        multi_workspace.retain_active_workspace(cx);
                    });
                }
                self.record_thread_access(&metadata.thread_id);
                self.active_entry = Some(ActiveEntry::Thread {
                    thread_id: metadata.thread_id,
                    session_id: metadata.session_id.clone(),
                    workspace: workspace.clone(),
                });
                self.update_entries(cx);
                self.dismiss_thread_switcher(cx);
                Self::load_agent_thread_in_workspace(workspace, metadata, true, None, window, cx);
            }
            ThreadSwitcherSelection::Thread {
                metadata,
                workspace:
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    },
            } => {
                self.record_thread_access(&metadata.thread_id);
                self.dismiss_thread_switcher(cx);
                self.open_workspace_and_activate_thread(
                    metadata.clone(),
                    folder_paths.clone(),
                    project_group_key,
                    None,
                    Vec::new(),
                    window,
                    cx,
                );
            }
            ThreadSwitcherSelection::Terminal {
                metadata,
                workspace,
            } => {
                self.dismiss_thread_switcher(cx);
                self.activate_terminal_entry(metadata.clone(), workspace.clone(), true, window, cx);
            }
        }
    }

    fn toggle_thread_switcher_impl(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_switcher) = &self.thread_switcher {
            thread_switcher.update(cx, |switcher, cx| {
                if select_last {
                    switcher.select_previous(&SelectPrevious, window, cx);
                } else {
                    switcher.select_next(&SelectNext, window, cx);
                }
            });
            return;
        }

        let entries = self.mru_entries_for_switcher(cx);
        if entries.len() < 2 {
            return;
        }

        let weak_multi_workspace = self.multi_workspace.clone();

        // Snapshot the active entry (thread or terminal) so dismissal can
        // restore it.
        let original_active_entry = self.active_entry.clone();
        let original_metadata = match &original_active_entry {
            Some(ActiveEntry::Thread { thread_id, .. }) => {
                entries.iter().find_map(|entry| match entry {
                    ThreadSwitcherEntry::Thread(entry)
                        if *thread_id == entry.metadata.thread_id =>
                    {
                        Some(entry.metadata.clone())
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let original_workspace = self
            .multi_workspace
            .upgrade()
            .map(|mw| mw.read(cx).workspace().clone());

        let thread_switcher = cx.new(|cx| ThreadSwitcher::new(entries, select_last, window, cx));

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(&thread_switcher, window, {
            let thread_switcher = thread_switcher.clone();
            move |this, _emitter, event: &ThreadSwitcherEvent, window, cx| match event {
                ThreadSwitcherEvent::Preview(selection) => {
                    this.preview_switcher_selection(selection, window, cx);
                    let focus = thread_switcher.focus_handle(cx);
                    window.focus(&focus, cx);
                }
                ThreadSwitcherEvent::Confirmed(selection) => {
                    this.confirm_switcher_selection(selection, window, cx);
                }
                ThreadSwitcherEvent::Dismissed => {
                    if let Some(mw) = weak_multi_workspace.upgrade() {
                        if let Some(original_ws) = &original_workspace {
                            mw.update(cx, |mw, cx| {
                                mw.activate(original_ws.clone(), None, window, cx);
                            });
                        }
                    }
                    match &original_active_entry {
                        Some(ActiveEntry::Thread { .. }) => {
                            if let (Some(metadata), Some(original_ws)) =
                                (&original_metadata, &original_workspace)
                            {
                                this.active_entry = Some(ActiveEntry::Thread {
                                    thread_id: metadata.thread_id,
                                    session_id: metadata.session_id.clone(),
                                    workspace: original_ws.clone(),
                                });
                                this.update_entries(cx);
                                Self::load_agent_thread_in_workspace(
                                    original_ws,
                                    metadata,
                                    false,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Some(ActiveEntry::Terminal {
                            terminal_id,
                            workspace,
                        }) => {
                            let terminal_id = *terminal_id;
                            let workspace = workspace.clone();
                            this.active_entry = Some(ActiveEntry::Terminal {
                                terminal_id,
                                workspace: workspace.clone(),
                            });
                            this.update_entries(cx);
                            workspace.update(cx, |workspace, cx| {
                                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                    panel.update(cx, |panel, cx| {
                                        panel.activate_terminal(terminal_id, false, window, cx);
                                    });
                                }
                            });
                        }
                        None => {}
                    }
                    this.dismiss_thread_switcher(cx);
                }
            }
        }));

        subscriptions.push(cx.subscribe_in(
            &thread_switcher,
            window,
            |this, _emitter, _event: &gpui::DismissEvent, _window, cx| {
                this.dismiss_thread_switcher(cx);
            },
        ));

        let focus = thread_switcher.focus_handle(cx);
        let overlay_view = gpui::AnyView::from(thread_switcher.clone());

        // Replay the initial preview that was emitted during construction
        // before subscriptions were wired up.
        let initial_preview = thread_switcher
            .read(cx)
            .selected_entry()
            .map(ThreadSwitcherEntry::selection);

        self.thread_switcher = Some(thread_switcher);
        self._thread_switcher_subscriptions = subscriptions;
        if let Some(mw) = self.multi_workspace.upgrade() {
            mw.update(cx, |mw, cx| {
                mw.set_sidebar_overlay(Some(overlay_view), cx);
            });
        }

        if let Some(selection) = initial_preview {
            self.preview_switcher_selection(&selection, window, cx);
        }

        window.focus(&focus, cx);
    }

    fn render_rename_title_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .h_full()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.finish_entry_rename(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                this.finish_entry_rename(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.finish_entry_rename(window, cx);
                }),
            )
            .child(self.rename_editor.clone())
            .into_any_element()
    }

    fn render_thread(
        &self,
        ix: usize,
        thread: &ThreadEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_notification = self.contents.is_thread_notified(&thread.metadata.thread_id);

        let title: SharedString = thread.metadata.display_title();
        let metadata = thread.metadata.clone();
        let thread_workspace = thread.workspace.clone();

        let is_hovered = self.hovered_thread_index == Some(ix);
        let is_selected = is_active;
        let is_draft = thread.draft.is_some();
        let is_empty_draft = thread.draft == Some(DraftKind::Empty);
        let can_request_stop = matches!(
            thread.status,
            AgentThreadStatus::Running
                | AgentThreadStatus::WaitingForConfirmation
                | AgentThreadStatus::Unconfirmed
        );
        let is_renaming =
            self.rename_target == Some(RenameTarget::Thread(thread.metadata.thread_id));

        let thread_id_for_actions = thread.metadata.thread_id;
        let session_id_for_delete = thread.metadata.session_id.clone();
        let focus_handle = self.focus_handle.clone();
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let id = SharedString::from(format!("thread-entry-{}", ix));

        let color = cx.theme().colors();
        let sidebar_bg = color.panel_background;
        let button_hover_bg = color.element_background;
        let button_active_bg = color.element_active;

        let timestamp: SharedString = if is_empty_draft {
            SharedString::default()
        } else {
            format_history_entry_timestamp(Self::thread_display_time(&thread.metadata)).into()
        };

        let worktrees = apply_worktree_label_mode(
            thread.worktrees.clone(),
            cx.flag_value::<AgentThreadWorktreeLabelFlag>(),
        );

        let (icon, icon_svg) = if is_draft {
            (IconName::Circle, None)
        } else {
            (thread.icon, thread.icon_from_external_svg.clone())
        };

        let title_generating = thread.is_title_generating
            || self
                .regenerating_titles
                .contains_key(&thread.metadata.thread_id);

        let thread_item = ThreadItem::new(id, title.clone())
            .base_bg(sidebar_bg)
            .compact(Self::is_compact(cx))
            .icon(icon)
            .when(is_draft, |this| {
                this.icon_color(Color::Custom(cx.theme().colors().icon_muted.opacity(0.2)))
            })
            .status(thread.status)
            .when_some(icon_svg, |this, svg| {
                this.custom_icon_from_external_svg(svg)
            })
            .worktrees(worktrees)
            .timestamp(timestamp)
            .highlight_positions(thread.highlight_positions.to_vec())
            .title_generating(title_generating)
            .notified(has_notification)
            .when(thread.diff_stats.lines_added > 0, |this| {
                this.added(thread.diff_stats.lines_added as usize)
            })
            .when(thread.diff_stats.lines_removed > 0, |this| {
                this.removed(thread.diff_stats.lines_removed as usize)
            })
            .selected(is_selected)
            .focused(is_focused)
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.is_truncated(false).title_slot(title_editor)
            })
            .when(is_hovered && !is_renaming, |this| {
                let rename_button = IconButton::new(("rename-thread", ix), IconName::Pencil)
                    .hover_background(button_hover_bg)
                    .active_background(button_active_bg)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus_handle = focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                "Rename Thread",
                                &RenameSelectedThread,
                                &focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click({
                        let title = title.clone();
                        cx.listener(move |this, _, window, cx| {
                            this.start_renaming_entry(
                                ix,
                                RenameTarget::Thread(thread_id_for_actions),
                                title.clone(),
                                window,
                                cx,
                            );
                        })
                    });

                let contextual_action: Option<AnyElement> = if can_request_stop {
                    Some(
                        IconButton::new("stop-thread", IconName::Stop)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Error)
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .tooltip(Tooltip::text(
                                if thread.status == AgentThreadStatus::Unconfirmed {
                                    "Request Stop (Activity Unconfirmed)"
                                } else {
                                    "Stop Generation"
                                },
                            ))
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.stop_thread(&thread_id_for_actions, cx);
                            }))
                            .into_any_element(),
                    )
                } else {
                    match thread.draft {
                        Some(DraftKind::Empty) => None,
                        Some(DraftKind::WithContent) => Some(
                            IconButton::new("discard_thread", IconName::Close)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Discard Draft"))
                                .on_click({
                                    let thread_workspace = thread_workspace.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        this.remove_draft(
                                            thread_id_for_actions,
                                            &thread_workspace,
                                            window,
                                            cx,
                                        );
                                    })
                                })
                                .into_any_element(),
                        ),
                        None => Some(
                            IconButton::new("archive-thread", IconName::Archive)
                                .hover_background(button_hover_bg)
                                .active_background(button_active_bg)
                                .icon_size(IconSize::Small)
                                .tooltip({
                                    let focus_handle = focus_handle.clone();
                                    move |_window, cx| {
                                        Tooltip::for_action_in(
                                            "Archive Thread",
                                            &ArchiveSelectedThread,
                                            &focus_handle,
                                            cx,
                                        )
                                    }
                                })
                                .on_click({
                                    let session_id = session_id_for_delete.clone();
                                    cx.listener(move |this, _, window, cx| {
                                        if let Some(ref session_id) = session_id {
                                            this.archive_thread(session_id, window, cx);
                                        }
                                    })
                                })
                                .into_any_element(),
                        ),
                    }
                };

                this.action_slot(
                    h_flex()
                        .gap_0p5()
                        .child(rename_button)
                        .when_some(contextual_action, |this, action| this.child(action)),
                )
            })
            .on_click({
                cx.listener(move |this, _, window, cx| {
                    this.selection = None;
                    match &thread_workspace {
                        ThreadEntryWorkspace::Open(workspace) => {
                            this.activate_thread(
                                metadata.clone(),
                                workspace,
                                false,
                                None,
                                window,
                                cx,
                            );
                        }
                        ThreadEntryWorkspace::Closed {
                            folder_paths,
                            project_group_key,
                        } => {
                            this.open_workspace_and_activate_thread(
                                metadata.clone(),
                                folder_paths.clone(),
                                project_group_key,
                                None,
                                Vec::new(),
                                window,
                                cx,
                            );
                        }
                    }
                })
            });

        let Some(menu) = self.thread_context_menu(ix, thread, None, cx) else {
            return thread_item.into_any_element();
        };
        right_click_menu(SharedString::from(format!("thread-context-menu-{}", ix)))
            .trigger(move |_, _, _| thread_item)
            .menu(menu)
            .into_any_element()
    }

    fn append_project_group_context_menu(
        mut menu: ContextMenu,
        group_key: ProjectGroupKey,
        multi_workspace: WeakEntity<MultiWorkspace>,
        cx: &App,
    ) -> ContextMenu {
        let (group_index, total_groups) = multi_workspace
            .read_with(cx, |mw, _| {
                let keys = mw.project_group_keys();
                let index = keys.iter().position(|k| k == &group_key);
                (index, keys.len())
            })
            .unwrap_or((None, 0));
        let shows_worktree_picker = multi_workspace
            .read_with(cx, |mw, cx| {
                worktree_picker_workspace(mw, &group_key, cx).is_some()
            })
            .unwrap_or(false);

        menu = menu.separator();
        if total_groups >= 2 {
            let can_move_left = group_index.is_some_and(|i| i > 0);
            let can_move_right = group_index.is_some_and(|i| i + 1 < total_groups);
            menu = menu
                .item(
                    ContextMenuEntry::new("Move Project Left")
                        .action(Box::new(MoveProjectUp))
                        .disabled(!can_move_left)
                        .handler({
                            let multi_workspace = multi_workspace.clone();
                            let group_key = group_key.clone();
                            move |_, cx| {
                                multi_workspace
                                    .update(cx, |mw, cx| {
                                        mw.move_project_group_up(&group_key, cx);
                                    })
                                    .ok();
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Move Project Right")
                        .action(Box::new(MoveProjectDown))
                        .disabled(!can_move_right)
                        .handler({
                            let multi_workspace = multi_workspace.clone();
                            let group_key = group_key.clone();
                            move |_, cx| {
                                multi_workspace
                                    .update(cx, |mw, cx| {
                                        mw.move_project_group_down(&group_key, cx);
                                    })
                                    .ok();
                            }
                        }),
                );
        }
        if shows_worktree_picker {
            let multi_workspace = multi_workspace.clone();
            let group_key = group_key.clone();
            menu = menu.entry("Switch Worktree…", None, move |window, cx| {
                let multi_workspace = multi_workspace.clone();
                let group_key = group_key.clone();
                window.defer(cx, move |window, cx| {
                    open_worktree_picker(&multi_workspace, &group_key, window, cx);
                });
            });
        }
        menu.entry("Close Project", None, move |window, cx| {
            multi_workspace
                .update(cx, |mw, cx| {
                    mw.remove_project_group(&group_key, window, cx)
                        .detach_and_log_err(cx);
                })
                .ok();
        })
    }

    fn group_context_menu_for_tab(
        &self,
        group_key: ProjectGroupKey,
    ) -> impl Fn(&mut Window, &mut App) -> Entity<ContextMenu> + 'static {
        let multi_workspace = self.multi_workspace.clone();
        move |window: &mut Window, cx: &mut App| {
            let multi_workspace = multi_workspace.clone();
            let group_key = group_key.clone();
            ContextMenu::build(window, cx, move |menu, _window, cx| {
                Self::append_project_group_context_menu(menu, group_key, multi_workspace, cx)
            })
        }
    }

    /// The right-click menu of a thread row or tab; drafts have none in the classic sidebar.
    fn thread_context_menu(
        &self,
        ix: usize,
        thread: &ThreadEntry,
        group_key: Option<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) -> Option<Box<dyn Fn(&mut Window, &mut App) -> Entity<ContextMenu> + 'static>> {
        let multi_workspace = self.multi_workspace.clone();
        let in_agent_panel = Self::in_agent_panel(cx);
        if thread.draft.is_some() {
            return in_agent_panel
                .then_some(group_key)
                .flatten()
                .map(|key| {
                    let multi_workspace = multi_workspace.clone();
                    Box::new(move |window: &mut Window, cx: &mut App| {
                        let multi_workspace = multi_workspace.clone();
                        let key = key.clone();
                        ContextMenu::build(window, cx, move |menu, _window, cx| {
                            Self::append_project_group_context_menu(menu, key, multi_workspace, cx)
                        })
                    }) as Box<dyn Fn(&mut Window, &mut App) -> Entity<ContextMenu> + 'static>
                });
        }
        let session_id = thread.metadata.session_id.clone()?;
        let title = thread.metadata.display_title();
        let thread_workspace = thread.workspace.clone();
        let sidebar = cx.weak_entity();

        let active_workspace = self.active_workspace(cx);
        let thread_workspace = match &thread_workspace {
            ThreadEntryWorkspace::Open(workspace) => Some(workspace.clone()),
            ThreadEntryWorkspace::Closed { .. } => None,
        };

        let is_zed_thread = thread.metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref();
        let can_open_as_markdown = thread.is_live || is_zed_thread;
        let folder_paths = thread.metadata.folder_paths().clone();

        Some(Box::new({
            let thread_id = thread.metadata.thread_id;
            let markdown_title = Some(thread.metadata.display_title());
            let rename_title = title;
            move |_window: &mut Window, cx: &mut App| {
                let session_id = session_id.clone();
                let sidebar = sidebar.clone();
                let active_workspace = active_workspace.clone();
                let thread_workspace = thread_workspace.clone();
                let markdown_title = markdown_title.clone();
                let rename_title = rename_title.clone();
                let folder_paths = folder_paths.clone();
                let multi_workspace = multi_workspace.clone();
                let group_key = group_key.clone();
                ContextMenu::build(_window, cx, move |mut menu, _window, cx| {
                    menu = menu.entry("Rename Title", None, {
                        let sidebar = sidebar.clone();
                        let rename_title = rename_title.clone();
                        move |window, cx| {
                            sidebar
                                .update(cx, |sidebar, cx| {
                                    sidebar.start_renaming_entry(
                                        ix,
                                        RenameTarget::Thread(thread_id),
                                        rename_title.clone(),
                                        window,
                                        cx,
                                    );
                                })
                                .ok();
                        }
                    });

                    if is_zed_thread {
                        menu = menu.entry("Regenerate Thread Title", None, {
                            let session_id = session_id.clone();
                            let sidebar = sidebar.clone();
                            let thread_workspace = thread_workspace.clone();
                            let folder_paths = folder_paths.clone();
                            move |_window, cx| {
                                sidebar
                                    .update(cx, |sidebar, cx| {
                                        sidebar.regenerate_thread_title(
                                            &session_id,
                                            thread_id,
                                            folder_paths.clone(),
                                            thread_workspace.clone(),
                                            cx,
                                        );
                                    })
                                    .ok();
                            }
                        });
                    }

                    if can_open_as_markdown {
                        menu = menu.entry("Open Thread as Markdown", None, {
                            let session_id = session_id.clone();
                            let markdown_title = markdown_title.clone();
                            let thread_workspace = thread_workspace.clone();
                            move |window, cx| {
                                if let Some(thread_workspace) = thread_workspace.as_ref()
                                    && let Some(panel) =
                                        thread_workspace.read(cx).panel::<AgentPanel>(cx)
                                {
                                    let opened = panel.update(cx, |panel, cx| {
                                        panel.open_thread_as_markdown(
                                            thread_id,
                                            thread_workspace.clone(),
                                            window,
                                            cx,
                                        )
                                    });
                                    if opened {
                                        return;
                                    }
                                }

                                if is_zed_thread && let Some(active_workspace) = &active_workspace {
                                    Self::open_closed_native_thread_as_markdown(
                                        &session_id,
                                        markdown_title.clone(),
                                        active_workspace,
                                        window,
                                        cx,
                                    );
                                }
                            }
                        });
                    }

                    let menu = menu.separator().entry("Archive Thread", None, {
                        let session_id = session_id.clone();
                        move |window, cx| {
                            sidebar
                                .update(cx, |sidebar, cx| {
                                    sidebar.archive_thread(&session_id, window, cx);
                                })
                                .ok();
                        }
                    });
                    if in_agent_panel && let Some(group_key) = group_key {
                        Self::append_project_group_context_menu(
                            menu,
                            group_key,
                            multi_workspace,
                            cx,
                        )
                    } else {
                        menu
                    }
                })
            }
        }))
    }

    fn render_terminal(
        &self,
        ix: usize,
        terminal: &TerminalEntry,
        is_active: bool,
        is_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = ElementId::from(format!("terminal-{}", terminal.metadata.terminal_id));
        let timestamp = format_history_entry_timestamp(terminal.metadata.created_at);
        let is_hovered = self.hovered_thread_index == Some(ix);
        let color = cx.theme().colors();
        let sidebar_bg = color.panel_background;
        let button_hover_bg = color.element_background;
        let button_active_bg = color.element_active;
        let metadata = terminal.metadata.clone();
        let workspace = terminal.workspace.clone();
        let can_access = workspace.can_access_terminal(&metadata, cx);
        let focus_handle = self.focus_handle.clone();
        let worktrees = apply_worktree_label_mode(
            terminal.worktrees.clone(),
            cx.flag_value::<AgentThreadWorktreeLabelFlag>(),
        );
        let is_renaming =
            self.rename_target == Some(RenameTarget::Terminal(terminal.metadata.terminal_id));
        let rename_title_editor = is_renaming.then(|| self.render_rename_title_editor(cx));

        let display_title = terminal.metadata.display_title();
        let (icon_char, title, highlight_positions) =
            match split_leading_icon_char(&display_title, &terminal.highlight_positions) {
                Some((icon_char, title, positions)) => (Some(icon_char), title, positions),
                None => (None, display_title, terminal.highlight_positions.clone()),
            };

        let terminal_item = ThreadItem::new(id, title)
            .base_bg(sidebar_bg)
            .compact(Self::is_compact(cx))
            .icon(IconName::Terminal)
            .when_some(icon_char, |this, icon_char| this.icon_char(icon_char))
            .worktrees(worktrees)
            .timestamp(timestamp)
            .notified(terminal.has_notification)
            .highlight_positions(highlight_positions)
            .selected(is_active)
            .focused(is_focused)
            .hovered(is_hovered)
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    this.hovered_thread_index = Some(ix);
                } else if this.hovered_thread_index == Some(ix) {
                    this.hovered_thread_index = None;
                }
                cx.notify();
            }))
            .when_some(rename_title_editor, |this, title_editor| {
                this.is_truncated(false).title_slot(title_editor)
            })
            .when(is_hovered && !is_renaming && can_access, |this| {
                this.action_slot(
                    IconButton::new("close-terminal", IconName::Close)
                        .hover_background(button_hover_bg)
                        .active_background(button_active_bg)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip({
                            let focus_handle = focus_handle.clone();
                            move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Close Terminal",
                                    &ArchiveSelectedThread,
                                    &focus_handle,
                                    cx,
                                )
                            }
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_terminal(&metadata, &workspace, window, cx);
                        })),
                )
            })
            .on_click(cx.listener({
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                move |this, _, window, cx| {
                    this.selection = None;
                    this.activate_terminal_entry(
                        metadata.clone(),
                        workspace.clone(),
                        false,
                        window,
                        cx,
                    );
                }
            }));

        right_click_menu(SharedString::from(format!("terminal-context-menu-{ix}")))
            .trigger(move |_, _, _| terminal_item)
            .menu(self.terminal_context_menu(ix, terminal, None, cx))
            .into_any_element()
    }

    /// The right-click menu of a terminal row or tab.
    fn terminal_context_menu(
        &self,
        ix: usize,
        terminal: &TerminalEntry,
        group_key: Option<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) -> impl Fn(&mut Window, &mut App) -> Entity<ContextMenu> + 'static {
        let terminal_id = terminal.metadata.terminal_id;
        let rename_title = terminal.metadata.editable_title();
        let sidebar = cx.weak_entity();
        let multi_workspace = self.multi_workspace.clone();
        let in_agent_panel = Self::in_agent_panel(cx);

        move |window: &mut Window, cx: &mut App| {
            let store = TerminalThreadMetadataStore::global(cx).read(cx);
            let live = sidebar.upgrade().is_none_or(|sidebar| {
                Self::terminal_is_live(&sidebar.read(cx).workspace_stores(cx), terminal_id, cx)
            });
            let forget = store
                .entry(terminal_id)
                .filter(|_| store.can_forget_unlocated_terminal(terminal_id))
                .filter(|_| !live)
                .cloned();
            let sidebar = sidebar.clone();
            let rename_title = rename_title.clone();
            let multi_workspace = multi_workspace.clone();
            let group_key = group_key.clone();
            ContextMenu::build(window, cx, move |menu, _window, cx| {
                let rename_sidebar = sidebar.clone();
                let mut menu = menu.entry("Rename Title", None, move |window, cx| {
                    rename_sidebar
                        .update(cx, |sidebar, cx| {
                            sidebar.start_renaming_entry(
                                ix,
                                RenameTarget::Terminal(terminal_id),
                                rename_title.clone(),
                                window,
                                cx,
                            );
                        })
                        .ok();
                });
                if let Some(metadata) = forget {
                    menu = menu.entry("Forget Terminal Record…", None, move |window, cx| {
                        sidebar
                            .update(cx, |sidebar, cx| {
                                sidebar.forget_terminal_record(metadata.clone(), window, cx);
                            })
                            .ok();
                    });
                }
                if in_agent_panel && let Some(group_key) = group_key {
                    Self::append_project_group_context_menu(menu, group_key, multi_workspace, cx)
                } else {
                    menu
                }
            })
        }
    }

    fn terminal_is_live(
        stores: &[Entity<workspace::WorkspaceStore>],
        terminal_id: TerminalId,
        cx: &App,
    ) -> bool {
        Self::registered_workspaces(stores, cx)
            .into_iter()
            .filter_map(|(_, workspace)| workspace.read(cx).panel::<AgentPanel>(cx))
            .any(|panel| panel.read(cx).has_live_or_pending_terminal(terminal_id, cx))
    }

    fn forget_terminal_record(
        &self,
        metadata: TerminalThreadMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let terminal_id = metadata.terminal_id;
        let stores = self.workspace_stores(cx);
        let terminal_is_live = move |stores: &[Entity<workspace::WorkspaceStore>], cx: &App| {
            Self::terminal_is_live(stores, terminal_id, cx)
        };
        if terminal_is_live(&stores, cx) {
            return;
        }
        let origin_window = window.window_handle();
        let confirm = window.prompt(
            gpui::PromptLevel::Warning,
            "Forget Terminal Record?",
            Some("This removes the saved record. Any external terminal session will keep running."),
            &["Cancel", "Forget"],
            cx,
        );
        // Keep cleanup independent of the sidebar and window that asked for confirmation.
        cx.spawn(async move |this, cx| {
            if !matches!(confirm.await, Ok(1)) {
                return;
            }
            let forget = cx.update(|cx| {
                let store = TerminalThreadMetadataStore::global(cx);
                if store.read(cx).entry(terminal_id) != Some(&metadata)
                    || terminal_is_live(&stores, cx)
                {
                    return None;
                }
                Some(store.update(cx, |store, cx| {
                    store.forget_unlocated_terminal(terminal_id, cx)
                }))
            });
            let Some(forget) = forget else { return };
            match forget.await {
                Ok(false) => {}
                Ok(true) => cx.update(|cx| {
                    for (owner_window, workspace) in Self::registered_workspaces(&stores, cx) {
                        let Some(panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
                            continue;
                        };
                        owner_window
                            .update(cx, |root, window, cx| {
                                if let Ok(owner) = root.downcast::<MultiWorkspace>()
                                    && owner.read(cx).workspaces().any(|held| held == &workspace)
                                {
                                    panel.update(cx, |panel, cx| {
                                        panel.discard_forgotten_terminal(terminal_id, window, cx)
                                    });
                                }
                            })
                            .log_err();
                    }
                    this.update(cx, |this, cx| this.update_entries(cx)).ok();
                }),
                Err(error) => {
                    log::error!("failed to forget terminal record {terminal_id}: {error:#}");
                    cx.update(|cx| {
                        let workspace = std::iter::once(origin_window)
                            .chain(cx.active_window())
                            .chain(cx.windows())
                            .filter_map(|window| window.downcast::<MultiWorkspace>())
                            .find_map(|window| {
                                window.read(cx).ok().map(|owner| owner.workspace().clone())
                            });
                        if let Some(workspace) = workspace {
                            workspace.update(cx, |workspace, cx| {
                                workspace.show_error(
                                    "Failed to forget the terminal record. Try again from the terminal menu."
                                        .to_owned(),
                                    cx,
                                );
                            });
                        }
                    });
                }
            }
        })
        .detach();
    }

    fn render_filter_input(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .min_w_0()
            .flex_1()
            .capture_action(
                cx.listener(|this, _: &editor::actions::Newline, window, cx| {
                    this.editor_confirm(window, cx);
                }),
            )
            .child(self.filter_editor.clone())
    }

    fn render_recent_projects_popover_anchor(
        &self,
        workspace: WeakEntity<Workspace>,
        window_project_groups: Vec<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = workspace
            .upgrade()
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let popover_handle = self.recent_projects_popover_handle.clone();

        PopoverMenu::new("agent-panel-recent-projects-menu")
            .with_handle(popover_handle)
            .menu(move |window, cx| {
                Some(SidebarRecentProjects::popover(
                    workspace.clone(),
                    window_project_groups.clone(),
                    focus_handle.clone(),
                    window,
                    cx,
                ))
            })
            .trigger(
                ui::ButtonLike::new("agent-panel-recent-projects-anchor")
                    .size(ButtonSize::None)
                    .style(ButtonStyle::Transparent),
            )
            .anchor(gpui::Anchor::TopRight)
    }

    fn render_recent_projects_button(
        &self,
        in_agent_panel: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let multi_workspace = self.multi_workspace.upgrade();

        let workspace = multi_workspace
            .as_ref()
            .map(|mw| mw.read(cx).workspace().downgrade());

        let focus_handle = workspace
            .as_ref()
            .and_then(|ws| ws.upgrade())
            .map(|w| w.read(cx).focus_handle(cx))
            .unwrap_or_else(|| cx.focus_handle());

        let window_project_groups: Vec<ProjectGroupKey> = multi_workspace
            .as_ref()
            .map(|mw| mw.read(cx).project_group_keys())
            .unwrap_or_default();

        let popover_handle = self.recent_projects_popover_handle.clone();

        PopoverMenu::new("sidebar-recent-projects-menu")
            .with_handle(popover_handle)
            .menu(move |window, cx| {
                workspace.as_ref().map(|ws| {
                    SidebarRecentProjects::popover(
                        ws.clone(),
                        window_project_groups.clone(),
                        focus_handle.clone(),
                        window,
                        cx,
                    )
                })
            })
            .trigger_with_tooltip(
                IconButton::new("open-project", IconName::FolderAdd)
                    .icon_size(IconSize::Small)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent)),
                |_window, cx| Tooltip::for_action("Add Project", &OpenRecent::default(), cx),
            )
            .map(|menu| {
                if in_agent_panel {
                    // Beside the agent panel's new-thread button, opening downwards like its menu.
                    menu.anchor(gpui::Anchor::TopRight)
                } else {
                    menu.offset(gpui::Point {
                        x: px(-2.0),
                        y: px(-2.0),
                    })
                    .anchor(gpui::Anchor::BottomRight)
                }
            })
    }

    fn new_thread_in_group(
        &mut self,
        _: &NewThreadInGroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_entry(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(
                    &key,
                    NewEntryTarget::LastCreatedKind,
                    window,
                    cx,
                );
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_entry(&workspace, window, cx);
        }
    }

    fn new_terminal_thread(
        &mut self,
        _: &NewTerminalThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();

        if let Some(key) = self.selected_group_key() {
            self.set_group_expanded(&key, true, cx);
            self.selection = None;
            if let Some(workspace) = self.workspace_for_group(&key, cx) {
                self.create_new_terminal(&workspace, window, cx);
            } else {
                self.open_workspace_and_create_entry(&key, NewEntryTarget::Terminal, window, cx);
            }
        } else if let Some(workspace) = self.active_workspace(cx) {
            self.create_new_terminal(&workspace, window, cx);
        }
    }

    fn remove_draft(
        &mut self,
        draft_id: ThreadId,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self
            .active_entry
            .as_ref()
            .is_some_and(|entry| entry.is_active_thread(&draft_id));
        let neighbor = self
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id
                )
            })
            .and_then(|position| self.neighboring_activatable_entry(position, cx));

        let activate_panel_draft = !(was_active && neighbor.is_some());

        let removed_from_panel = if let ThreadEntryWorkspace::Open(workspace) = workspace {
            workspace.update(cx, |workspace, cx| {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        if activate_panel_draft {
                            panel.remove_thread(draft_id, window, cx);
                        } else {
                            panel.remove_thread_without_activating_draft(draft_id, window, cx);
                        }
                    });
                    true
                } else {
                    false
                }
            })
        } else {
            false
        };

        if !removed_from_panel {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.delete(draft_id, cx);
            });
        }

        let draft_group_key = self.group_key_for_entry_workspace(workspace, cx);
        if was_active {
            self.active_entry = None;
            if !activate_panel_draft {
                if neighbor
                    .as_ref()
                    .is_some_and(|neighbor| self.activate_entry(neighbor, window, cx))
                {
                    if let Some(group_key) = draft_group_key.as_ref() {
                        self.maybe_remove_empty_project_group_in_agent_panel(group_key, window, cx);
                    }
                    return;
                }
                self.sync_active_entry_from_active_workspace(cx);
            }
        }
        if let Some(group_key) = draft_group_key.as_ref() {
            self.maybe_remove_empty_project_group_in_agent_panel(group_key, window, cx);
        }

        self.update_entries(cx);
    }

    fn create_new_entry(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        if self.should_create_terminal_for_workspace(workspace, cx) {
            self.create_new_terminal(workspace, window, cx);
        } else {
            self.create_new_thread(workspace, window, cx);
        }
    }

    fn should_create_terminal_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> bool {
        workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .is_some_and(|panel| panel.read(cx).should_create_terminal_for_new_entry(cx))
    }

    fn create_new_thread(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        let draft_id = workspace.update(cx, |workspace, cx| {
            let panel = workspace.panel::<AgentPanel>(cx)?;
            let draft_id = panel.update(cx, |panel, cx| {
                panel.activate_new_thread(true, AgentThreadSource::Sidebar, window, cx);
                panel.active_thread_id(cx)
            });
            workspace.focus_panel::<AgentPanel>(window, cx);
            draft_id
        });

        if let Some(draft_id) = draft_id {
            self.active_entry = Some(ActiveEntry::Thread {
                thread_id: draft_id,
                session_id: None,
                workspace: workspace.clone(),
            });
        }
    }

    fn create_new_terminal(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if workspace_path_list(workspace, cx).paths().is_empty() {
            return;
        }

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.activate(workspace.clone(), None, window, cx);
        });

        workspace.update(cx, |workspace, cx| {
            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                panel.update(cx, |panel, cx| {
                    panel.new_terminal(Some(workspace), AgentThreadSource::Sidebar, window, cx);
                });
            }
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
    }

    fn selected_group_key(&self) -> Option<ProjectGroupKey> {
        let ix = self.selection?;
        match self.contents.entries.get(ix) {
            Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
            Some(ListEntry::Thread(_) | ListEntry::Terminal(_)) => {
                (0..ix)
                    .rev()
                    .find_map(|i| match self.contents.entries.get(i) {
                        Some(ListEntry::ProjectHeader { key, .. }) => Some(key.clone()),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    /// Return the active workspace when it belongs to the group
    /// Otherwise, return the workspace for project path.
    fn workspace_for_group(&self, key: &ProjectGroupKey, cx: &App) -> Option<Entity<Workspace>> {
        let mw = self.multi_workspace.upgrade()?;
        let mw = mw.read(cx);
        let active = mw.workspace().clone();
        let active_key = active.read(cx).project_group_key(cx);
        if active_key == *key {
            Some(active)
        } else {
            mw.workspace_for_paths(key.path_list(), key.host(), cx)
        }
    }

    /// Activates or opens a workspace for the group, preferring its last active one.
    pub(crate) fn activate_or_open_workspace_for_group(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_or_open_workspace_for_group_internal(key, false, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn activate_or_open_workspace_for_group_and_open_agent_panel(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_or_open_workspace_for_group_internal(key, true, window, cx);
    }

    fn activate_or_open_workspace_for_group_internal(
        &mut self,
        key: &ProjectGroupKey,
        open_agent_panel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self
            .multi_workspace
            .upgrade()
            .and_then(|mw| mw.read(cx).last_active_workspace_for_group(key, cx))
            .or_else(|| self.workspace_for_group(key, cx));
        if let Some(workspace) = workspace {
            let already_active = self.is_active_workspace(&workspace, cx);
            if !already_active {
                self.activate_workspace(&workspace, window, cx);
            }
            if open_agent_panel {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_panel::<AgentPanel>(window, cx);
                });
            }
            if already_active {
                return;
            }
        } else {
            self.open_workspace_for_group(key, open_agent_panel, window, cx);
        }
        self.selection = None;
        self.active_entry = None;
    }

    fn active_project_group_key(&self, cx: &App) -> Option<ProjectGroupKey> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let multi_workspace = multi_workspace.read(cx);
        Some(multi_workspace.project_group_key_for_workspace(multi_workspace.workspace(), cx))
    }

    fn active_project_header_position(&self, cx: &App) -> Option<usize> {
        let active_key = self.active_project_group_key(cx)?;
        self.contents
            .project_header_indices
            .iter()
            .position(|&entry_ix| {
                matches!(
                    &self.contents.entries[entry_ix],
                    ListEntry::ProjectHeader { key, .. } if *key == active_key
                )
            })
    }

    fn cycle_project_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };

        let header_count = self.contents.project_header_indices.len();
        if header_count == 0 {
            return;
        }

        let current_pos = self.active_project_header_position(cx);

        let next_pos = match current_pos {
            Some(pos) => {
                if forward {
                    (pos + 1) % header_count
                } else {
                    (pos + header_count - 1) % header_count
                }
            }
            None => 0,
        };

        let header_entry_ix = self.contents.project_header_indices[next_pos];
        let Some(ListEntry::ProjectHeader { key, .. }) = self.contents.entries.get(header_entry_ix)
        else {
            return;
        };
        let key = key.clone();

        // Uncollapse the target group so that threads become visible.
        self.set_group_expanded(&key, true, cx);

        if let Some(workspace) = self.multi_workspace.upgrade().and_then(|mw| {
            mw.read(cx)
                .workspace_for_paths(key.path_list(), key.host(), cx)
        }) {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.activate(workspace, None, window, cx);
                multi_workspace.retain_active_workspace(cx);
            });
        } else {
            self.open_workspace_for_group(&key, false, window, cx);
        }
    }

    fn on_next_project(&mut self, _: &NextProject, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(true, window, cx);
    }

    fn on_previous_project(
        &mut self,
        _: &PreviousProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_project_impl(false, window, cx);
    }

    fn cycle_thread_impl(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let thread_indices: Vec<usize> = self
            .contents
            .entries
            .iter()
            .enumerate()
            .filter_map(|(ix, entry)| match entry {
                ListEntry::Thread(_) => Some(ix),
                ListEntry::Terminal(terminal)
                    if terminal
                        .workspace
                        .can_access_terminal(&terminal.metadata, cx) =>
                {
                    Some(ix)
                }
                ListEntry::ProjectHeader { .. } | ListEntry::Terminal(_) => None,
            })
            .collect();

        if thread_indices.is_empty() {
            return;
        }

        let current_thread_pos = self.active_entry.as_ref().and_then(|active| {
            thread_indices
                .iter()
                .position(|&ix| active.matches_entry(&self.contents.entries[ix]))
        });

        let next_pos = match current_thread_pos {
            Some(pos) => {
                let count = thread_indices.len();
                if forward {
                    (pos + 1) % count
                } else {
                    (pos + count - 1) % count
                }
            }
            None => 0,
        };

        let entry_ix = thread_indices[next_pos];
        match &self.contents.entries[entry_ix] {
            ListEntry::Thread(thread) => {
                let metadata = thread.metadata.clone();
                match &thread.workspace {
                    ThreadEntryWorkspace::Open(workspace) => {
                        let workspace = workspace.clone();
                        self.activate_thread(metadata, &workspace, true, None, window, cx);
                    }
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        let folder_paths = folder_paths.clone();
                        let project_group_key = project_group_key.clone();
                        self.open_workspace_and_activate_thread(
                            metadata,
                            folder_paths,
                            &project_group_key,
                            None,
                            Vec::new(),
                            window,
                            cx,
                        );
                    }
                }
            }
            ListEntry::Terminal(terminal) => {
                let metadata = terminal.metadata.clone();
                let workspace = terminal.workspace.clone();
                self.activate_terminal_entry(metadata, workspace, true, window, cx);
            }
            ListEntry::ProjectHeader { .. } => {}
        }
    }

    fn on_next_thread(&mut self, _: &NextThread, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(true, window, cx);
    }

    fn on_previous_thread(
        &mut self,
        _: &PreviousThread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cycle_thread_impl(false, window, cx);
    }

    fn render_no_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let message = if has_query {
            "No threads match your search."
        } else {
            "No threads yet"
        };

        v_flex()
            .id("sidebar-no-results")
            .p_4()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        ProjectEmptyState::new(
            "Threads Sidebar",
            self.focus_handle(cx),
            KeyBinding::for_action(&workspace::Open::default(), cx),
        )
        .on_open_project(|_, window, cx| {
            let side = match AgentSettings::get_global(cx).sidebar_side() {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            };
            telemetry::event!("Sidebar Add Project Clicked", side = side);
            window.dispatch_action(
                Open {
                    create_new_window: Some(false),
                }
                .boxed_clone(),
                cx,
            );
        })
        .on_clone_repo(|_, window, cx| {
            window.dispatch_action(git::Clone.boxed_clone(), cx);
        })
    }

    fn render_sidebar_header(
        &self,
        no_open_projects: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_query = self.has_filter_query(cx);
        let compact = Self::is_compact(cx);
        let SidebarWindowControls {
            traffic_lights,
            left: left_window_controls,
            right: right_window_controls,
        } = SidebarWindowControls::new(self.side(cx), window, cx);
        let title_bar_visible = TitleBarSettings::is_title_bar_visible(window, cx);
        let in_status_bar = workspace::title_bar_in_status_bar(cx);
        let header_height = sidebar_header_height(window, cx);

        h_flex()
            .debug_selector(|| "sidebar-header".into())
            .h(header_height)
            .map(|header| {
                if !title_bar_visible {
                    return header.mt_px();
                }
                match window.window_decorations() {
                    // Without projects there's no bottom border to match the title bar's.
                    Decorations::Client { .. } => apply_title_bar_insets(
                        header,
                        left_window_controls,
                        right_window_controls,
                        no_open_projects,
                    ),
                    Decorations::Server if in_status_bar => header,
                    Decorations::Server => header.mt_px().pb_px(),
                }
            })
            .when(left_window_controls, |this| {
                this.children(Self::render_left_window_controls(window, cx))
            })
            .map(|this| {
                if traffic_lights {
                    this.pl(px(ui::utils::TRAFFIC_LIGHT_PADDING))
                } else if !left_window_controls {
                    this.pl_1p5()
                } else {
                    this
                }
            })
            .when(traffic_lights && in_status_bar, |this| {
                this.child(traffic_light_drag_area(window, cx))
            })
            .when(!right_window_controls, |this| this.pr_1p5())
            .gap_1()
            .when(!no_open_projects, |this| {
                this.border_b_1()
                    .border_color(cx.theme().colors().border)
                    .when(traffic_lights && !compact, |this| {
                        this.child(Divider::vertical().color(ui::DividerColor::Border))
                    })
                    .when(!compact, |this| {
                        this.child(
                            div()
                                .debug_selector(|| "sidebar-header-search".into())
                                .ml_1()
                                .child(
                                    Icon::new(IconName::MagnifyingGlass)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .child(self.render_filter_input(cx))
                    .child(
                        h_flex()
                            .gap_1()
                            .when(
                                self.selection.is_some()
                                    && !self.filter_editor.focus_handle(cx).is_focused(window),
                                |this| this.child(KeyBinding::for_action(&FocusSidebarFilter, cx)),
                            )
                            .when(has_query && !compact, |this| {
                                this.child(
                                    IconButton::new("clear_filter", IconName::Close)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text("Clear Search"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_filter_editor_text(window, cx);
                                            this.update_entries(cx);
                                        })),
                                )
                            }),
                    )
            })
            .when(right_window_controls, |this| {
                this
                    // Without projects, nothing flex-grows to push right-side window controls
                    // to the edge.
                    .when(no_open_projects, |this| this.justify_end())
                    .children(Self::render_right_window_controls(window, cx))
            })
    }

    fn render_left_window_controls(window: &Window, cx: &mut App) -> Option<AnyElement> {
        platform_title_bar::render_left_window_controls(
            cx.button_layout(),
            Box::new(CloseWindow),
            window,
        )
    }

    fn render_right_window_controls(window: &Window, cx: &mut App) -> Option<AnyElement> {
        platform_title_bar::render_right_window_controls(
            cx.button_layout(),
            Box::new(CloseWindow),
            window,
        )
    }

    fn render_sidebar_toggle_button(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let on_right = AgentSettings::get_global(_cx).sidebar_side() == SidebarSide::Right;

        sidebar_side_context_menu("sidebar-toggle-menu", _cx)
            .anchor(if on_right {
                gpui::Anchor::BottomRight
            } else {
                gpui::Anchor::BottomLeft
            })
            .attach(if on_right {
                gpui::Anchor::TopRight
            } else {
                gpui::Anchor::TopLeft
            })
            .trigger(move |_is_active, _window, _cx| {
                let icon = if on_right {
                    IconName::ThreadsSidebarRightOpen
                } else {
                    IconName::ThreadsSidebarLeftOpen
                };
                IconButton::new("sidebar-close-toggle", icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::element(move |_window, cx| {
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .justify_between()
                                    .child(Label::new("Toggle Sidebar"))
                                    .child(KeyBinding::for_action(&ToggleWorkspaceSidebar, cx)),
                            )
                            .child(
                                h_flex()
                                    .pt_1()
                                    .gap_2()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .justify_between()
                                    .child(Label::new("Focus Sidebar"))
                                    .child(KeyBinding::for_action(&FocusWorkspaceSidebar, cx)),
                            )
                            .into_any_element()
                    }))
                    .on_click(|_, window, cx| {
                        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
                            multi_workspace.update(cx, |multi_workspace, cx| {
                                multi_workspace.close_sidebar(window, cx);
                            });
                        }
                    })
            })
    }

    fn render_sidebar_bottom_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_archive = matches!(self.view, SidebarView::Archive(..));
        let on_right = self.side(cx) == SidebarSide::Right;

        h_flex()
            .p_1()
            .gap_1()
            .when(on_right, |this| this.flex_row_reverse())
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(self.render_sidebar_toggle_button(cx))
            .child(
                IconButton::new("history", IconName::Clock)
                    .icon_size(IconSize::Small)
                    .toggle_state(is_archive)
                    .tooltip(move |_, cx| {
                        let label = if is_archive {
                            "Hide Thread History"
                        } else {
                            "Show Thread History"
                        };
                        Tooltip::for_action(label, &ToggleThreadHistory, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_archive(&ToggleThreadHistory, window, cx);
                    })),
            )
            .child(div().flex_1())
            .child(self.render_recent_projects_button(false, cx))
    }

    fn active_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        self.multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
    }

    fn show_thread_import_modal(
        &mut self,
        source: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        telemetry::event!(
            "Agent Threads Import Clicked",
            source = source,
            side = match self.side(cx) {
                SidebarSide::Left => "left",
                SidebarSide::Right => "right",
            }
        );

        let Some(active_workspace) = self.active_workspace(cx) else {
            return;
        };

        let Some(agent_registry_store) = AgentRegistryStore::try_global(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .clone();

        let workspace_handle = active_workspace.downgrade();
        let multi_workspace = self.multi_workspace.clone();

        active_workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                ThreadImportModal::new(
                    agent_server_store,
                    agent_registry_store,
                    workspace_handle.clone(),
                    multi_workspace.clone(),
                    window,
                    cx,
                )
            });
        });
    }

    fn should_render_acp_import_onboarding(&self, cx: &App) -> bool {
        let has_external_agents = self
            .active_workspace(cx)
            .map(|ws| {
                ws.read(cx)
                    .project()
                    .read(cx)
                    .agent_server_store()
                    .read(cx)
                    .has_external_agents()
            })
            .unwrap_or(false);

        has_external_agents && !AcpThreadImportOnboarding::dismissed(cx)
    }

    fn render_acp_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on_import = cx.listener(|this, _, window, cx| {
            this.show_archive(window, cx);
            this.show_thread_import_modal("external_agent_onboarding", window, cx);
        });
        render_import_onboarding_banner(
            "acp",
            "Looking for threads from external agents?",
            "Import threads from agents like Claude Agent, Codex, and more, whether started in Zed or another client.",
            if verbose_labels {
                "Import Threads from External Agents"
            } else {
                "Import Threads"
            },
            |_, _window, cx| AcpThreadImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn should_render_cross_channel_import_onboarding(&self, cx: &App) -> bool {
        !CrossChannelImportOnboarding::dismissed(cx)
            && !self.cross_channel_import_channels.is_empty()
    }

    fn render_cross_channel_import_onboarding(
        &mut self,
        verbose_labels: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let channel_names = self
            .cross_channel_import_channels
            .iter()
            .map(SharedString::as_str)
            .join(" and ");

        let description = format!(
            "Import threads from {} to continue where you left off.",
            channel_names
        );

        let on_import = cx.listener(|this, _, _window, cx| {
            telemetry::event!(
                "Agent Threads Import Clicked",
                source = "cross_channel_onboarding",
                side = match this.side(cx) {
                    SidebarSide::Left => "left",
                    SidebarSide::Right => "right",
                }
            );
            CrossChannelImportOnboarding::dismiss(cx);
            if let Some(workspace) = this.active_workspace(cx) {
                workspace.update(cx, |workspace, cx| {
                    import_threads_from_other_channels(workspace, cx);
                });
            }
        });
        render_import_onboarding_banner(
            "channel",
            "Threads found from other channels",
            description,
            if verbose_labels {
                "Import Threads from Other Channels"
            } else {
                "Import Threads"
            },
            |_, _window, cx| CrossChannelImportOnboarding::dismiss(cx),
            on_import,
            cx,
        )
    }

    fn toggle_archive(
        &mut self,
        _: &ToggleThreadHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.view {
            SidebarView::ThreadList => {
                self.show_archive(window, cx);
            }
            SidebarView::Archive(_) => self.show_thread_list(window, cx),
        }
    }

    fn show_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = match self.side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Thread History Viewed", side = side);

        let Some(active_workspace) = self
            .multi_workspace
            .upgrade()
            .map(|w| w.read(cx).workspace().clone())
        else {
            return;
        };
        let Some(agent_panel) = active_workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };

        let agent_server_store = active_workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .downgrade();

        let agent_connection_store = agent_panel.read(cx).connection_store().downgrade();

        let archive_view = cx.new(|cx| {
            ThreadsArchiveView::new(
                active_workspace.downgrade(),
                agent_connection_store.clone(),
                agent_server_store.clone(),
                window,
                cx,
            )
        });

        let subscription = cx.subscribe_in(
            &archive_view,
            window,
            |this, _, event: &ThreadsArchiveViewEvent, window, cx| match event {
                ThreadsArchiveViewEvent::Close => {
                    this.show_thread_list(window, cx);
                }
                ThreadsArchiveViewEvent::Activate { thread } => {
                    this.open_thread_from_archive(thread.clone(), window, cx);
                }
                ThreadsArchiveViewEvent::CancelRestore { thread_id } => {
                    if let Some(cancel) = this
                        .restoring_tasks
                        .get(thread_id)
                        .and_then(|restore| restore.cancel.as_ref())
                    {
                        // The worktree worker may still be settling a Git mutation.
                        cancel.close();
                    } else if let Some(restore) = this.restoring_tasks.remove(thread_id)
                        && let Some((workspace, modal_id)) = restore.connection_modal
                    {
                        cx.spawn_in(window, async move |_, cx| {
                            remote_connection::dismiss_owned_connection_modal(
                                &workspace, modal_id, cx,
                            );
                        })
                        .detach();
                    }
                    if this.pending_thread_activation == Some(*thread_id) {
                        this.pending_thread_activation = None;
                    }
                }
                ThreadsArchiveViewEvent::Import => {
                    this.show_thread_import_modal("thread_history", window, cx);
                }
                ThreadsArchiveViewEvent::NewThread => {
                    this.show_thread_list(window, cx);
                    if let Some(workspace) = this.active_workspace(cx) {
                        this.create_new_entry(&workspace, window, cx);
                    }
                }
            },
        );

        self._subscriptions.push(subscription);
        self.view = SidebarView::Archive(archive_view.clone());
        archive_view.update(cx, |view, cx| view.focus_filter_editor(window, cx));
        self.serialize(cx);
        cx.notify();
    }

    fn show_thread_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.view = SidebarView::ThreadList;
        self._subscriptions.clear();
        // The filter is not shown while the list lives in the agent panel.
        if !Self::in_agent_panel(cx) {
            let handle = self.filter_editor.read(cx).focus_handle(cx);
            handle.focus(window, cx);
        }
        self.serialize(cx);
        cx.notify();
    }
}

fn render_import_onboarding_banner(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    button_label: impl Into<SharedString>,
    on_dismiss: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_import: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let bg = cx.theme().colors().text_accent;

    v_flex()
        .min_w_0()
        .w_full()
        .p_2()
        .border_t_1()
        .border_color(cx.theme().colors().border)
        .bg(linear_gradient(
            360.,
            linear_color_stop(bg.opacity(0.06), 1.),
            linear_color_stop(bg.opacity(0.), 0.),
        ))
        .child(
            h_flex()
                .min_w_0()
                .w_full()
                .gap_1()
                .items_start()
                .justify_between()
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .child(Label::new(title).size(LabelSize::Small)),
                )
                .child(
                    IconButton::new(
                        SharedString::from(format!("close-{id}-onboarding")),
                        IconName::Close,
                    )
                    .icon_size(IconSize::Small)
                    .on_click(on_dismiss),
                ),
        )
        .child(
            Label::new(description)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .mb_2(),
        )
        .child(
            Button::new(SharedString::from(format!("import-{id}")), button_label)
                .full_width()
                .style(ButtonStyle::OutlinedCustom(cx.theme().colors().border))
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(IconName::Download)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(on_import),
        )
}

impl WorkspaceSidebar for Sidebar {
    fn width(&self, _cx: &App) -> Pixels {
        self.width
    }

    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool {
        let thread_store = ThreadMetadataStore::global(cx).read(cx);
        let terminal_store = TerminalThreadMetadataStore::global(cx).read(cx);
        let git_paths = |worktree_paths: &WorktreePaths| {
            legacy_delta_main_paths(worktree_paths)
                .unwrap_or_else(|| worktree_paths.main_worktree_path_list().clone())
        };
        let old_group_paths = old_worktree_paths.main_worktree_path_list();
        let old_folder_paths = old_worktree_paths.folder_path_list();
        let old_git_paths = old_folder_paths
            .ordered_paths()
            .map(|old_folder_path| {
                new_git_worktree_paths
                    .ordered_pairs()
                    .find(|(_, folder_path)| *folder_path == old_folder_path)
                    .map(|(git_main_path, _)| git_main_path.clone())
            })
            .collect::<Option<Vec<_>>>()
            .map(|git_main_paths| PathList::new(&git_main_paths))
            .unwrap_or_else(|| git_paths(old_worktree_paths));
        let repository_changed = old_git_paths != *new_git_worktree_paths.main_worktree_path_list();
        let stays_in_old_group = |worktree_paths: &WorktreePaths| {
            worktree_paths.folder_path_list() != old_folder_paths
                && (!repository_changed || git_paths(worktree_paths) != old_git_paths)
        };
        thread_store
            .entries_for_main_worktree_path(old_group_paths, None)
            .any(|thread| {
                stays_in_old_group(&thread.worktree_paths)
                    && (!thread.is_draft()
                        || agent_ui::draft_prompt_store::display_label_for_draft(
                            None,
                            thread.thread_id,
                            cx,
                        )
                        .is_some())
            })
            || terminal_store
                .entries_for_main_worktree_path(old_group_paths, None)
                .any(|terminal| stays_in_old_group(&terminal.worktree_paths))
    }

    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>) {
        // `None` is the reset gesture, which hands the width back to the setting.
        self.width_set_by_user = width.is_some();
        self.width = width
            .unwrap_or_else(|| AgentSettings::get_global(cx).threads_sidebar.default_width)
            .clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
        cx.notify();
    }

    fn has_notifications(&self, _cx: &App) -> bool {
        !self.contents.notified_threads.is_empty() || !self.contents.notified_terminals.is_empty()
    }

    fn is_threads_list_view_active(&self) -> bool {
        matches!(self.view, SidebarView::ThreadList)
    }

    fn side(&self, cx: &App) -> SidebarSide {
        AgentSettings::get_global(cx).sidebar_side()
    }

    fn prepare_for_focus(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.selection = None;
        cx.notify();
    }

    fn toggle_thread_switcher(
        &mut self,
        select_last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_thread_switcher_impl(select_last, window, cx);
    }

    fn cycle_project(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_project_impl(forward, window, cx);
    }

    fn cycle_thread(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle_thread_impl(forward, window, cx);
    }

    fn import_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An open switcher may be previewing another workspace, and its
        // focus-loss handler would switch back once the modal takes focus,
        // hiding the modal. Dismiss it first so it restores the original
        // workspace and focus, then open the modal there.
        if let Some(thread_switcher) = self.thread_switcher.clone() {
            thread_switcher.update(cx, |thread_switcher, cx| thread_switcher.dismiss(cx));
            cx.defer_in(window, |this, window, cx| {
                this.show_thread_import_modal("action", window, cx);
            });
            return;
        }
        self.show_thread_import_modal("action", window, cx);
    }

    fn agent_panel_tabs_view(&mut self, cx: &mut Context<Self>) -> Option<AnyView> {
        if !Self::in_agent_panel(cx) {
            return None;
        }
        let sidebar = cx.entity();
        let row = self
            .agent_panel_tabs_row
            .get_or_insert_with(|| cx.new(|cx| ThreadTabsRow::new(&sidebar, cx)))
            .clone();
        Some(row.into())
    }

    fn render_agent_panel_tabs(
        &mut self,
        slots: workspace::AgentPanelTabSlotsBuilder,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !Self::in_agent_panel(cx) {
            return None;
        }
        let sidebar = cx.entity();
        let row = self
            .agent_panel_tabs_row
            .get_or_insert_with(|| cx.new(|cx| ThreadTabsRow::new(&sidebar, cx)))
            .clone();
        row.update(cx, |row, _| row.set_slots_builder(slots));
        Some(AnyView::from(row).into_any_element())
    }

    fn render_agent_panel_recent_projects_popover(
        &mut self,
        workspace: WeakEntity<Workspace>,
        window_project_groups: Vec<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !Self::in_agent_panel(cx) {
            return None;
        }
        Some(
            self.render_recent_projects_popover_anchor(workspace, window_project_groups, cx)
                .into_any_element(),
        )
    }

    fn open_agent_panel_recent_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recent_projects_popover_handle.show(window, cx);
    }

    fn agent_panel_active_session_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        let entry = self.active_entry.as_ref()?;
        let workspace = entry.workspace();
        (!workspace.read(cx).project_group_key(cx).is_empty()).then(|| workspace.clone())
    }

    fn agent_panel_history(&self, cx: &App) -> Option<AnyView> {
        match &self.view {
            SidebarView::Archive(archive_view) if Self::in_agent_panel(cx) => {
                Some(archive_view.clone().into())
            }
            _ => None,
        }
    }

    fn toggle_thread_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.toggle_archive(&ToggleThreadHistory, window, cx);
    }

    fn serialized_state(&self, _cx: &App) -> Option<String> {
        let serialized = SerializedSidebar {
            width: self.width_set_by_user.then(|| f32::from(self.width)),
            width_set_by_user: self.width_set_by_user,
            active_view: match self.view {
                SidebarView::ThreadList => SerializedSidebarView::ThreadList,
                SidebarView::Archive(_) => SerializedSidebarView::History,
            },
        };
        serde_json::to_string(&serialized).ok()
    }

    fn restore_serialized_state(
        &mut self,
        state: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(serialized) = serde_json::from_str::<SerializedSidebar>(state).log_err() {
            // Legacy widths other than the old 300-pixel default imply a manual resize
            if let Some(width) = serialized
                .width
                .filter(|width| serialized.width_set_by_user || *width != 300.0)
            {
                self.width = px(width).clamp(THREADS_LIST_MIN_WIDTH, THREADS_LIST_MAX_WIDTH);
                self.width_set_by_user = true;
            }
            if serialized.active_view == SerializedSidebarView::History {
                cx.defer_in(window, |this, window, cx| {
                    this.show_archive(window, cx);
                });
            }
        }
        cx.notify();
    }
}

impl gpui::EventEmitter<workspace::SidebarEvent> for Sidebar {}

impl Focusable for Sidebar {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _titlebar_height = ui::utils::platform_title_bar_height(window);
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let sticky_header = self.render_sticky_header(window, cx);

        let color = cx.theme().colors();
        let bg = color.background.blend(color.panel_background);

        let no_open_projects = !self.contents.has_open_projects;
        let no_search_results = self.contents.entries.is_empty();
        let terminal_load_error = TerminalThreadMetadataStore::try_global(cx)
            .and_then(|store| store.read(cx).load_error().cloned());

        v_flex()
            .id("workspace-sidebar")
            .key_context(self.dispatch_context(window, cx))
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::editor_move_down))
            .on_action(cx.listener(Self::editor_move_up))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::expand_selected_entry))
            .on_action(cx.listener(Self::collapse_selected_entry))
            .on_action(cx.listener(Self::toggle_selected_fold))
            .on_action(cx.listener(Self::fold_all))
            .on_action(cx.listener(Self::unfold_all))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::archive_selected_thread))
            .on_action(cx.listener(Self::rename_selected_thread))
            .on_action(cx.listener(Self::new_thread_in_group))
            .on_action(cx.listener(Self::new_terminal_thread))
            .on_action(cx.listener(Self::toggle_archive))
            .on_action(cx.listener(Self::focus_sidebar_filter))
            .on_action(cx.listener(Self::on_toggle_thread_switcher))
            .on_action(cx.listener(Self::on_next_project))
            .on_action(cx.listener(Self::on_previous_project))
            .on_action(cx.listener(Self::on_next_thread))
            .on_action(cx.listener(Self::on_previous_thread))
            .on_action(cx.listener(|this, _: &OpenRecent, window, cx| {
                this.recent_projects_popover_handle.toggle(window, cx);
            }))
            .font(ui_font)
            .map(|el| {
                let on_left = self.side(cx) == SidebarSide::Left;
                match window.window_decorations() {
                    Decorations::Server => el.h_full().w(self.width),
                    // With client-side decorations the sidebar owns the window
                    // corners on its side, so round them like the title bar and
                    // status bar do. The sidebar is stretched 1px outwards over
                    // the window border on untiled edges (with compensating
                    // padding) so its rounded background lines up exactly with
                    // the window shape, avoiding a transparent gap in the
                    // rounded corners.
                    Decorations::Client { tiling, .. } => el
                        .absolute()
                        .top(if tiling.top { px(0.) } else { px(-1.) })
                        .bottom(if tiling.bottom { px(0.) } else { px(-1.) })
                        .when(!tiling.top, |el| el.pt_px())
                        .when(!tiling.bottom, |el| el.pb_px())
                        .map(|el| {
                            if on_left {
                                el.right(px(0.))
                                    .left(if tiling.left { px(0.) } else { px(-1.) })
                                    .when(!tiling.left, |el| el.pl(px(1.)))
                            } else {
                                el.left(px(0.))
                                    .right(if tiling.right { px(0.) } else { px(-1.) })
                                    .when(!tiling.right, |el| el.pr(px(1.)))
                            }
                        })
                        .when(on_left && !(tiling.top || tiling.left), |el| {
                            el.rounded_tl(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(on_left && !(tiling.bottom || tiling.left), |el| {
                            el.rounded_bl(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(!on_left && !(tiling.top || tiling.right), |el| {
                            el.rounded_tr(CLIENT_SIDE_DECORATION_ROUNDING)
                        })
                        .when(!on_left && !(tiling.bottom || tiling.right), |el| {
                            el.rounded_br(CLIENT_SIDE_DECORATION_ROUNDING)
                        }),
                }
            })
            .bg(bg)
            .when(self.side(cx) == SidebarSide::Left, |el| el.border_r_1())
            .when(self.side(cx) == SidebarSide::Right, |el| el.border_l_1())
            .border_color(color.border)
            .map(|this| match &self.view {
                SidebarView::ThreadList => this
                    .child(self.render_sidebar_header(no_open_projects, window, cx))
                    .when_some(terminal_load_error, |this, error| {
                        this.child(
                            div()
                                .id("terminal-metadata-load-error")
                                .p_2()
                                .flex_shrink_0()
                                .child(
                                    Label::new(error)
                                        .size(LabelSize::Small)
                                        .color(Color::Warning),
                                ),
                        )
                    })
                    .map(|this| {
                        if no_open_projects {
                            this.child(self.render_empty_state(cx))
                        } else {
                            this.child(
                                v_flex()
                                    .relative()
                                    .flex_1()
                                    .overflow_hidden()
                                    .child(
                                        list(
                                            self.list_state.clone(),
                                            cx.processor(Self::render_list_entry),
                                        )
                                        .flex_1()
                                        .size_full(),
                                    )
                                    .when(no_search_results, |this| {
                                        this.child(self.render_no_results(cx))
                                    })
                                    .when_some(sticky_header, |this, header| this.child(header))
                                    .custom_scrollbars(
                                        Scrollbars::new(ScrollAxes::Vertical)
                                            .tracked_scroll_handle(&self.list_state),
                                        window,
                                        cx,
                                    ),
                            )
                        }
                    }),
                SidebarView::Archive(archive_view) => this.child(archive_view.clone()),
            })
            .map(|this| {
                let show_acp = self.should_render_acp_import_onboarding(cx);
                let show_cross_channel = self.should_render_cross_channel_import_onboarding(cx);

                let verbose = *self
                    .import_banners_use_verbose_labels
                    .get_or_insert(show_acp && show_cross_channel);

                this.when(show_acp, |this| {
                    this.child(self.render_acp_import_onboarding(verbose, cx))
                })
                .when(show_cross_channel, |this| {
                    this.child(self.render_cross_channel_import_onboarding(verbose, cx))
                })
            })
            .child(self.render_sidebar_bottom_bar(cx))
    }
}

fn all_thread_infos_for_workspace(
    workspace: &Entity<Workspace>,
    cx: &App,
) -> impl Iterator<Item = ActiveThreadInfo> {
    let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
        return None.into_iter().flatten();
    };
    let agent_panel = agent_panel.read(cx);
    let threads = agent_panel
        .conversation_views()
        .into_iter()
        .filter_map(|conversation_view| {
            let is_waiting_for_input = conversation_view
                .read(cx)
                .root_thread_is_waiting_for_input(cx);
            let conversation_thread_id = conversation_view.read(cx).parent_id();
            let thread_view = conversation_view.read(cx).root_thread_view()?;
            let thread_view_ref = thread_view.read(cx);
            let thread = thread_view_ref.thread.read(cx);

            let icon = thread_view_ref.agent_icon;
            let icon_from_external_svg = thread_view_ref.agent_icon_from_external_svg.clone();
            let title = thread
                .title()
                .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
            let is_title_generating = thread_view_ref
                .as_native_thread(cx)
                .is_some_and(|native_thread| native_thread.read(cx).is_generating_title());
            let session_id = thread.session_id().clone();
            let is_background = agent_panel.is_retained_thread(&conversation_thread_id);

            let status = if is_waiting_for_input {
                AgentThreadStatus::WaitingForConfirmation
            } else if thread.had_error() {
                AgentThreadStatus::Error
            } else {
                match thread.status() {
                    ThreadStatus::Unconfirmed => AgentThreadStatus::Unconfirmed,
                    ThreadStatus::Generating => AgentThreadStatus::Running,
                    ThreadStatus::Idle => AgentThreadStatus::Completed,
                }
            };

            let diff_stats = thread.action_log().read(cx).diff_stats(cx);

            Some(ActiveThreadInfo {
                session_id,
                title,
                status,
                icon,
                icon_from_external_svg,
                is_background,
                is_title_generating,
                diff_stats,
            })
        });

    Some(threads).into_iter().flatten()
}

pub fn dump_workspace_info(
    workspace: &mut Workspace,
    _: &DumpWorkspaceInfo,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<Workspace>,
) {
    use std::fmt::Write;

    let mut output = String::new();
    let this_entity = cx.entity();

    let multi_workspace = workspace.multi_workspace().and_then(|weak| weak.upgrade());
    let workspaces: Vec<gpui::Entity<Workspace>> = match &multi_workspace {
        Some(mw) => mw.read(cx).workspaces().cloned().collect(),
        None => vec![this_entity.clone()],
    };
    let active_workspace = multi_workspace
        .as_ref()
        .map(|mw| mw.read(cx).workspace().clone());

    writeln!(output, "MultiWorkspace: {} workspace(s)", workspaces.len()).ok();

    if let Some(mw) = &multi_workspace {
        let keys: Vec<_> = mw.read(cx).project_group_keys();
        writeln!(output, "Project group keys ({}):", keys.len()).ok();
        for key in keys {
            writeln!(output, "  - {key:?}").ok();
        }
    }

    writeln!(output).ok();

    for (index, ws) in workspaces.iter().enumerate() {
        let is_active = active_workspace.as_ref() == Some(ws);
        writeln!(
            output,
            "--- Workspace {index}{} ---",
            if is_active { " (active)" } else { "" }
        )
        .ok();

        // project_group_key_for_workspace internally reads the workspace,
        // so we can only call it for workspaces other than this_entity
        // (which is already being updated).
        if let Some(mw) = &multi_workspace {
            if *ws == this_entity {
                let workspace_key = workspace.project_group_key(cx);
                writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
            } else {
                let effective_key = mw.read(cx).project_group_key_for_workspace(ws, cx);
                let workspace_key = ws.read(cx).project_group_key(cx);
                if effective_key != workspace_key {
                    writeln!(
                        output,
                        "ProjectGroupKey (multi_workspace): {effective_key:?}"
                    )
                    .ok();
                    writeln!(
                        output,
                        "ProjectGroupKey (workspace, DISAGREES): {workspace_key:?}"
                    )
                    .ok();
                } else {
                    writeln!(output, "ProjectGroupKey: {effective_key:?}").ok();
                }
            }
        } else {
            let workspace_key = workspace.project_group_key(cx);
            writeln!(output, "ProjectGroupKey: {workspace_key:?}").ok();
        }

        // The action handler is already inside an update on `this_entity`,
        // so we must avoid a nested read/update on that same entity.
        if *ws == this_entity {
            dump_single_workspace(workspace, &mut output, cx);
        } else {
            ws.read_with(cx, |ws, cx| {
                dump_single_workspace(ws, &mut output, cx);
            });
        }
    }

    let project = workspace.project().clone();
    cx.spawn_in(window, async move |_this, cx| {
        let buffer = project
            .update(cx, |project, cx| project.create_buffer(None, false, cx))
            .await?;

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(output, cx);
        });

        let buffer = cx.new(|cx| {
            editor::MultiBuffer::singleton(buffer, cx).with_title("Workspace Info".into())
        });

        _this.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(
                Box::new(cx.new(|cx| {
                    let mut editor =
                        editor::Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                    editor.set_read_only(true);
                    editor.set_should_serialize(false, cx);
                    editor.set_breadcrumb_header("Workspace Info".into());
                    editor
                })),
                None,
                true,
                window,
                cx,
            );
        })
    })
    .detach_and_log_err(cx);
}

fn dump_single_workspace(workspace: &Workspace, output: &mut String, cx: &gpui::App) {
    use std::fmt::Write;

    let workspace_db_id = workspace.database_id();
    match workspace_db_id {
        Some(id) => writeln!(output, "Workspace DB ID: {id:?}").ok(),
        None => writeln!(output, "Workspace DB ID: (none)").ok(),
    };

    let project = workspace.project().read(cx);

    let repos: Vec<_> = project
        .repositories(cx)
        .values()
        .map(|repo| repo.read(cx).snapshot())
        .collect();

    writeln!(output, "Worktrees:").ok();
    for worktree in project.worktrees(cx) {
        let worktree = worktree.read(cx);
        let abs_path = worktree.abs_path();
        let visible = worktree.is_visible();

        let repo_info = repos
            .iter()
            .find(|snapshot| abs_path.starts_with(&*snapshot.work_directory_abs_path));

        let is_linked = repo_info.map(|s| s.is_linked_worktree()).unwrap_or(false);
        let main_worktree_path = repo_info.and_then(|s| s.main_worktree_abs_path());
        let branch = repo_info.and_then(|s| s.branch.as_ref().map(|b| b.ref_name.clone()));

        write!(output, "  - {}", abs_path.display()).ok();
        if !visible {
            write!(output, " (hidden)").ok();
        }
        if let Some(branch) = &branch {
            write!(output, " [branch: {branch}]").ok();
        }
        if is_linked {
            if let Some(main_worktree_path) = main_worktree_path {
                write!(
                    output,
                    " [linked worktree -> {}]",
                    main_worktree_path.display()
                )
                .ok();
            } else {
                write!(output, " [linked worktree]").ok();
            }
        }
        writeln!(output).ok();
    }

    if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
        let panel = panel.read(cx);

        let panel_workspace_id = panel.workspace_id();
        if panel_workspace_id != workspace_db_id {
            writeln!(
                output,
                "  \u{26a0} workspace ID mismatch! panel has {panel_workspace_id:?}, workspace has {workspace_db_id:?}"
            )
            .ok();
        }

        if let Some(thread) = panel.active_agent_thread(cx) {
            let thread = thread.read(cx);
            let title = thread.title().unwrap_or_else(|| "(untitled)".into());
            let session_id = thread.session_id();
            let status = match thread.status() {
                ThreadStatus::Unconfirmed => "unconfirmed",
                ThreadStatus::Idle => "idle",
                ThreadStatus::Generating => "generating",
            };
            let entry_count = thread.entries().len();
            write!(output, "Active thread: {title} (session: {session_id})").ok();
            write!(output, " [{status}, {entry_count} entries").ok();
            if panel
                .active_conversation_view()
                .is_some_and(|conversation_view| {
                    conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                })
            {
                write!(output, ", awaiting confirmation").ok();
            }
            writeln!(output, "]").ok();
        } else {
            writeln!(output, "Active thread: (none)").ok();
        }

        let background_threads = panel.retained_threads();
        if !background_threads.is_empty() {
            writeln!(
                output,
                "Background threads ({}): ",
                background_threads.len()
            )
            .ok();
            for (session_id, conversation_view) in background_threads {
                if let Some(thread_view) = conversation_view.read(cx).root_thread_view() {
                    let thread = thread_view.read(cx).thread.read(cx);
                    let title = thread.title().unwrap_or_else(|| "(untitled)".into());
                    let status = match thread.status() {
                        ThreadStatus::Unconfirmed => "unconfirmed",
                        ThreadStatus::Idle => "idle",
                        ThreadStatus::Generating => "generating",
                    };
                    let entry_count = thread.entries().len();
                    write!(output, "  - {title} (thread: {session_id:?})").ok();
                    write!(output, " [{status}, {entry_count} entries").ok();
                    if conversation_view
                        .read(cx)
                        .root_thread_is_waiting_for_input(cx)
                    {
                        write!(output, ", awaiting confirmation").ok();
                    }
                    writeln!(output, "]").ok();
                } else {
                    writeln!(output, "  - (not connected) (thread: {session_id:?})").ok();
                }
            }
        }
    } else {
        writeln!(output, "Agent panel: not loaded").ok();
    }

    writeln!(output).ok();
}
