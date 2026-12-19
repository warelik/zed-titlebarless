use anyhow::{Context as _, Result};
use collections::HashMap;
use fs::Fs;
use futures::{FutureExt, future::Shared};

use gpui::{
    AnyView, App, Context, Corners, DragMoveEvent, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, ManagedView, MouseButton, Pixels, Render, Subscription, Task, TaskExt, WeakEntity,
    Window, WindowId, actions, deferred, px,
};
pub use project::ProjectGroupKey;
use project::{DisableAiSettings, Project, WorktreePaths};
use remote::RemoteConnectionOptions;
use settings::Settings;
pub use settings::SidebarSide;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use ui::prelude::*;
use util::ResultExt;
use util::path_list::PathList;
use zed_actions::agents_sidebar::{ImportThreads, ToggleThreadSwitcher};

use agent_settings::AgentSettings;
use settings::SidebarDockPosition;
use ui::{ContextMenu, right_click_menu};

const SIDEBAR_RESIZE_HANDLE_SIZE: Pixels = px(6.0);

use crate::{
    CloseIntent, CloseSaveReceipts, CloseWindow, DockPosition, Event as WorkspaceEvent, Item,
    ItemCloseGuard, ModalView, OpenMode, OpenOptions, OpenVisible, Panel, Workspace, WorkspaceId,
    client_side_decorations_with_rounded_corners, open_remote_project_with_existing_connection,
    persistence::model::{MultiWorkspaceState, ssh_direct_marker},
};

actions!(
    multi_workspace,
    [
        /// Toggles the workspace switcher sidebar.
        ToggleWorkspaceSidebar,
        /// Closes the workspace sidebar.
        CloseWorkspaceSidebar,
        /// Moves focus to or from the workspace sidebar without closing it.
        FocusWorkspaceSidebar,
        /// Activates the next project in the sidebar.
        NextProject,
        /// Activates the previous project in the sidebar.
        PreviousProject,
        /// Moves the active project up in the sidebar.
        MoveProjectUp,
        /// Moves the active project down in the sidebar.
        MoveProjectDown,
        /// Activates the next thread in sidebar order.
        NextThread,
        /// Activates the previous thread in sidebar order.
        PreviousThread,
        /// Creates a new thread in the current workspace.
        NewThread,
        /// Moves the active project to a new window.
        MoveProjectToNewWindow,
    ]
);

#[derive(Default)]
pub struct SidebarRenderState {
    pub open: bool,
    pub side: SidebarSide,
}

pub fn sidebar_side_context_menu(
    id: impl Into<ElementId>,
    cx: &App,
) -> ui::RightClickMenu<ContextMenu> {
    let current_position = AgentSettings::get_global(cx).threads_sidebar.position;
    right_click_menu(id).menu(move |window, cx| {
        let fs = <dyn fs::Fs>::global(cx);
        ContextMenu::build(window, cx, move |mut menu, _, _cx| {
            let positions: [(SidebarDockPosition, &str); 2] = [
                (SidebarDockPosition::Left, "Left"),
                (SidebarDockPosition::Right, "Right"),
            ];
            for (position, label) in positions {
                let fs = fs.clone();
                menu = menu.toggleable_entry(
                    label,
                    position == current_position,
                    IconPosition::Start,
                    None,
                    move |_window, cx| {
                        let side = match position {
                            SidebarDockPosition::Left => "left",
                            SidebarDockPosition::Right => "right",
                        };
                        telemetry::event!("Sidebar Side Changed", side = side);
                        settings::update_settings_file(fs.clone(), cx, move |settings, _cx| {
                            settings
                                .agent
                                .get_or_insert_default()
                                .set_threads_sidebar_position(Some(position));
                        });
                    },
                );
            }
            menu
        })
    })
}

pub enum MultiWorkspaceEvent {
    ActiveWorkspaceChanged {
        source_workspace: Option<WeakEntity<Workspace>>,
    },
    WorkspaceAdded(Entity<Workspace>),
    WorkspaceRemoved(EntityId),
    ProjectGroupsChanged,
    SidebarChanged,
}

pub enum SidebarEvent {
    SerializeNeeded,
    ActiveSessionChanged,
}

pub type AgentPanelTabSlotsBuilder = std::rc::Rc<
    dyn Fn(&mut Window, &mut App) -> (Option<gpui::AnyElement>, Vec<gpui::AnyElement>),
>;

pub trait Sidebar: Focusable + Render + EventEmitter<SidebarEvent> + Sized {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&mut self, width: Option<Pixels>, cx: &mut Context<Self>);
    fn has_notifications(&self, cx: &App) -> bool;
    fn side(&self, _cx: &App) -> SidebarSide;

    fn is_threads_list_view_active(&self) -> bool {
        true
    }
    /// Whether the sidebar still lists, under the old group, saved threads or terminals that do not move with the re-keyed workspace.
    fn retains_project_group(
        &self,
        _old_worktree_paths: &WorktreePaths,
        _new_git_worktree_paths: &WorktreePaths,
        _cx: &App,
    ) -> bool {
        false
    }
    /// Makes focus reset back to the search editor upon toggling the sidebar from outside
    fn prepare_for_focus(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// Opens or cycles the thread switcher popup.
    fn toggle_thread_switcher(
        &mut self,
        _select_last: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Activates the next or previous project.
    fn cycle_project(&mut self, _forward: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Activates the next or previous thread in sidebar order.
    fn cycle_thread(&mut self, _forward: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Opens the modal that imports threads from external agents.
    fn import_threads(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Return an opaque JSON blob of sidebar-specific state to persist.
    fn serialized_state(&self, _cx: &App) -> Option<String> {
        None
    }

    /// Restore sidebar state from a previously-serialized blob.
    fn restore_serialized_state(
        &mut self,
        _state: &str,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// The unified session tab-rows view owned by the sidebar while
    /// `agent.threads_sidebar.in_agent_panel` is on.
    fn agent_panel_tabs_view(&mut self, _cx: &mut Context<Self>) -> Option<AnyView> {
        None
    }

    /// Renders the unified session tab rows with row-0 start/end controls.
    fn render_agent_panel_tabs(
        &mut self,
        _slots: AgentPanelTabSlotsBuilder,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        None
    }

    /// Renders the hidden/anchored recent-projects popover trigger for the
    /// agent panel's unified `+` menu.
    fn render_agent_panel_recent_projects_popover(
        &mut self,
        _workspace: WeakEntity<Workspace>,
        _window_project_groups: Vec<ProjectGroupKey>,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        None
    }

    /// Opens the recent-projects picker popover inside the agent panel.
    fn open_agent_panel_recent_projects(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Returns the workspace holding the last active project session so a
    /// rootless local scratch workspace can keep displaying it in the agent panel.
    fn agent_panel_active_session_workspace(&self, _cx: &App) -> Option<Entity<Workspace>> {
        None
    }

    /// The thread history, for the agent panel to show in place of the thread while it is open.
    fn agent_panel_history(&self, _cx: &App) -> Option<AnyView> {
        None
    }

    fn toggle_thread_history(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
}

pub trait SidebarHandle: 'static + Send + Sync {
    fn width(&self, cx: &App) -> Pixels;
    fn set_width(&self, width: Option<Pixels>, cx: &mut App);
    fn focus_handle(&self, cx: &App) -> FocusHandle;
    fn focus(&self, window: &mut Window, cx: &mut App);
    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App);
    fn has_notifications(&self, cx: &App) -> bool;
    fn to_any(&self) -> AnyView;
    fn clone_handle(&self) -> Box<dyn SidebarHandle>;
    fn entity_id(&self) -> EntityId;
    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App);
    fn cycle_project(&self, forward: bool, window: &mut Window, cx: &mut App);
    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App);
    fn import_threads(&self, window: &mut Window, cx: &mut App);

    fn is_threads_list_view_active(&self, cx: &App) -> bool;
    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool;

    fn side(&self, cx: &App) -> SidebarSide;
    fn serialized_state(&self, cx: &App) -> Option<String>;
    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App);

    fn agent_panel_tabs_view(&self, cx: &mut App) -> Option<AnyView>;
    fn render_agent_panel_tabs(
        &self,
        slots: AgentPanelTabSlotsBuilder,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<gpui::AnyElement>;
    fn render_agent_panel_recent_projects_popover(
        &self,
        workspace: WeakEntity<Workspace>,
        window_project_groups: Vec<ProjectGroupKey>,
        cx: &mut App,
    ) -> Option<gpui::AnyElement>;
    fn open_agent_panel_recent_projects(&self, window: &mut Window, cx: &mut App);
    fn agent_panel_active_session_workspace(&self, cx: &App) -> Option<Entity<Workspace>>;
    fn agent_panel_history(&self, cx: &App) -> Option<AnyView>;
    fn toggle_thread_history(&self, window: &mut Window, cx: &mut App);
}

#[derive(Clone)]
pub struct DraggedSidebar;

impl Render for DraggedSidebar {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl<T: Sidebar> SidebarHandle for Entity<T> {
    fn width(&self, cx: &App) -> Pixels {
        self.read(cx).width(cx)
    }

    fn set_width(&self, width: Option<Pixels>, cx: &mut App) {
        self.update(cx, |this, cx| this.set_width(width, cx))
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        let handle = self.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn prepare_for_focus(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.prepare_for_focus(window, cx));
    }

    fn has_notifications(&self, cx: &App) -> bool {
        self.read(cx).has_notifications(cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn clone_handle(&self) -> Box<dyn SidebarHandle> {
        Box::new(self.clone())
    }

    fn entity_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn toggle_thread_switcher(&self, select_last: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.toggle_thread_switcher(select_last, window, cx);
            });
        });
    }

    fn cycle_project(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.cycle_project(forward, window, cx);
            });
        });
    }

    fn cycle_thread(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.cycle_thread(forward, window, cx);
            });
        });
    }

    fn import_threads(&self, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.import_threads(window, cx);
            });
        });
    }

    fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.read(cx).is_threads_list_view_active()
    }

    fn retains_project_group(
        &self,
        old_worktree_paths: &WorktreePaths,
        new_git_worktree_paths: &WorktreePaths,
        cx: &App,
    ) -> bool {
        self.read(cx)
            .retains_project_group(old_worktree_paths, new_git_worktree_paths, cx)
    }

    fn side(&self, cx: &App) -> SidebarSide {
        self.read(cx).side(cx)
    }

    fn serialized_state(&self, cx: &App) -> Option<String> {
        self.read(cx).serialized_state(cx)
    }

    fn restore_serialized_state(&self, state: &str, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| {
            this.restore_serialized_state(state, window, cx)
        })
    }

    fn agent_panel_tabs_view(&self, cx: &mut App) -> Option<AnyView> {
        self.update(cx, |this, cx| this.agent_panel_tabs_view(cx))
    }

    fn render_agent_panel_tabs(
        &self,
        slots: AgentPanelTabSlotsBuilder,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<gpui::AnyElement> {
        self.update(cx, |this, cx| {
            this.render_agent_panel_tabs(slots, window, cx)
        })
    }

    fn render_agent_panel_recent_projects_popover(
        &self,
        workspace: WeakEntity<Workspace>,
        window_project_groups: Vec<ProjectGroupKey>,
        cx: &mut App,
    ) -> Option<gpui::AnyElement> {
        self.update(cx, |this, cx| {
            this.render_agent_panel_recent_projects_popover(workspace, window_project_groups, cx)
        })
    }

    fn open_agent_panel_recent_projects(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| {
            this.open_agent_panel_recent_projects(window, cx);
        });
    }

    fn agent_panel_active_session_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        self.read(cx).agent_panel_active_session_workspace(cx)
    }

    fn agent_panel_history(&self, cx: &App) -> Option<AnyView> {
        self.read(cx).agent_panel_history(cx)
    }

    fn toggle_thread_history(&self, window: &mut Window, cx: &mut App) {
        let entity = self.clone();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |this, cx| {
                this.toggle_thread_history(window, cx);
            });
        });
    }
}

/// Whether the threads sidebar's contents live in the agent panel rather than in the sidebar.
pub fn threads_sidebar_in_agent_panel(cx: &App) -> bool {
    AgentSettings::get_global(cx).threads_sidebar.in_agent_panel
}

#[derive(Clone)]
pub struct ProjectGroup {
    pub key: ProjectGroupKey,
    pub workspaces: Vec<Entity<Workspace>>,
    pub expanded: bool,
}

pub struct SerializedProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

fn redacted_route_host(key: &ProjectGroupKey) -> Option<&RemoteConnectionOptions> {
    key.host().filter(|host| {
        matches!(host, RemoteConnectionOptions::Ssh(ssh)
            if ssh.nickname.is_none() && ssh.unresolved_custom_route)
    })
}

pub(crate) fn assign_redacted_route_slots(groups: &mut [SerializedProjectGroupState]) {
    let mut next_slots = HashMap::default();
    // The persisted order distinguishes redacted routes without recording their arguments.
    let route_key = |key: &ProjectGroupKey| {
        redacted_route_host(key).map(|host| (key.path_list().clone(), host.identity().into_owned()))
    };
    for group in groups.iter() {
        if let (Some(key), Some(slot)) = (route_key(&group.key), group.key.redacted_route_slot()) {
            let next = next_slots.entry(key).or_insert(0);
            *next = (*next).max(slot + 1);
        }
    }
    for group in groups {
        if group.key.redacted_route_slot().is_none()
            && let Some(key) = route_key(&group.key)
        {
            let slot = next_slots.entry(key).or_insert(0);
            group.key = group.key.clone().with_redacted_route_slot(*slot);
            *slot += 1;
        }
    }
}

pub(crate) fn matches_restored_project_group(
    left: &ProjectGroupKey,
    right: &ProjectGroupKey,
) -> bool {
    if redacted_route_host(left).is_some() && redacted_route_host(right).is_some() {
        left.matches_identity_and_engine(right)
            && left.redacted_route_slot().is_some()
            && left.redacted_route_slot() == right.redacted_route_slot()
    } else {
        left.matches_persisted_route(right) && same_docker_name(left, right)
    }
}

fn can_migrate_restored_project_group(saved: &ProjectGroupKey, candidate: &ProjectGroupKey) -> bool {
    let (Some(RemoteConnectionOptions::Ssh(saved)), Some(RemoteConnectionOptions::Ssh(candidate))) =
        (saved.host(), candidate.host())
    else {
        return false;
    };
    let saved_marker = ssh_direct_marker(saved);
    let candidate_marker = ssh_direct_marker(candidate);
    (saved.nickname.is_none() && saved_marker.is_none())
        || (candidate.nickname.is_none() && candidate_marker.is_none())
        || (saved.nickname.is_some() && candidate.nickname.is_some())
        || (saved_marker == Some(false)
            && candidate_marker == Some(false)
            && saved.unresolved_custom_route != candidate.unresolved_custom_route)
}

fn matches_endpoint_and_docker_name(left: &ProjectGroupKey, right: &ProjectGroupKey) -> bool {
    left.matches_identity_and_engine(right) && same_docker_name(left, right)
}

fn same_docker_name(left: &ProjectGroupKey, right: &ProjectGroupKey) -> bool {
    match (left.host(), right.host()) {
        (Some(RemoteConnectionOptions::Docker(left)), Some(RemoteConnectionOptions::Docker(right))) => {
            left.name == right.name
        }
        _ => true,
    }
}

#[derive(Clone)]
pub struct ProjectGroupState {
    pub key: ProjectGroupKey,
    pub expanded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RemovalIntent {
    KeepProject,
    CloseProject,
}

/// One row per workspace held by this window. The displayed workspace is
/// always one of these rows. `pinned` records whether the workspace survives
/// being navigated away from; `activated_at` records when it was last
/// displayed.
struct HeldWorkspace {
    workspace: Entity<Workspace>,
    pinned: bool,
    activated_at: Option<u64>,
}

pub struct MultiWorkspace {
    window_id: WindowId,
    held: Vec<HeldWorkspace>,
    project_groups: Vec<ProjectGroupState>,
    /// Source of truth for which workspace is presented in this window, shared
    /// with each member `Workspace` so they can tell whether they own the
    /// platform window's title and edited indicator. This only exists to prevent
    /// Workspaces from having to read their parent MultiWorkspace to check
    /// chrome ownership, as that might cause a double lease. Kept in sync with
    /// `active_workspace`.
    active_workspace_id: Rc<Cell<EntityId>>,
    sidebar: Option<Box<dyn SidebarHandle>>,
    sidebar_open: bool,
    sidebar_overlay: Option<AnyView>,
    pending_bindings_popup: Option<AnyView>,
    pending_removal_tasks: Vec<Task<()>>,
    _serialize_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
    previous_focus_handle: Option<FocusHandle>,
}

impl EventEmitter<MultiWorkspaceEvent> for MultiWorkspace {}

impl MultiWorkspace {
    pub fn sidebar_side(&self, cx: &App) -> SidebarSide {
        self.sidebar
            .as_ref()
            .map_or(SidebarSide::Left, |s| s.side(cx))
    }

    pub fn sidebar_render_state(&self, cx: &App) -> SidebarRenderState {
        SidebarRenderState {
            open: self.sidebar_open()
                && self.multi_workspace_enabled(cx)
                && !threads_sidebar_in_agent_panel(cx),
            side: self.sidebar_side(cx),
        }
    }

    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let release_subscription = cx.on_release(|this: &mut MultiWorkspace, _cx| {
            if let Some(task) = this._serialize_task.take() {
                task.detach();
            }
            for task in std::mem::take(&mut this.pending_removal_tasks) {
                task.detach();
            }
        });
        let settings_subscription = cx.observe_global_in::<settings::SettingsStore>(window, {
            let mut previous_multi_workspace_enabled = !DisableAiSettings::get_global(cx)
                .disable_ai
                && AgentSettings::get_global(cx).enabled;
            let mut previous_in_agent_panel = threads_sidebar_in_agent_panel(cx);
            move |this, window, cx| {
                let multi_workspace_enabled = this.multi_workspace_enabled(cx);
                if previous_multi_workspace_enabled && !multi_workspace_enabled {
                    this.collapse_to_single_workspace(window, cx);
                }
                previous_multi_workspace_enabled = multi_workspace_enabled;

                let in_agent_panel = threads_sidebar_in_agent_panel(cx);
                if in_agent_panel != previous_in_agent_panel && multi_workspace_enabled {
                    if in_agent_panel && this.active_workspace_has_project(cx) {
                        this.retain_active_workspace(cx);
                    }
                    let sidebar_focus_handle = this
                        .sidebar
                        .as_ref()
                        .filter(|_| !in_agent_panel && this.sidebar_open)
                        .map(|sidebar| sidebar.focus_handle(cx));
                    for workspace in this.workspaces().cloned().collect::<Vec<_>>() {
                        workspace.update(cx, |workspace, _cx| {
                            workspace.set_sidebar_focus_handle(sidebar_focus_handle.clone());
                        });
                    }
                    cx.notify();
                }
                previous_in_agent_panel = in_agent_panel;
            }
        });
        Self::subscribe_to_workspace(&workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = Rc::new(Cell::new(workspace.entity_id()));
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, active_workspace_id.clone(), cx);
        });
        let mut this = Self {
            window_id: window.window_handle().window_id(),
            held: vec![HeldWorkspace {
                workspace,
                pinned: false,
                activated_at: Some(0),
            }],
            project_groups: Vec::new(),
            active_workspace_id,
            sidebar: None,
            sidebar_open: false,
            sidebar_overlay: None,
            pending_bindings_popup: None,
            pending_removal_tasks: Vec::new(),
            _serialize_task: None,
            _subscriptions: vec![release_subscription, settings_subscription],
            previous_focus_handle: None,
        };
        if this.multi_workspace_enabled(cx)
            && threads_sidebar_in_agent_panel(cx)
            && this.active_workspace_has_project(cx)
        {
            this.retain_active_workspace(cx);
        }
        this
    }

    pub fn register_sidebar<T: Sidebar>(&mut self, sidebar: Entity<T>, cx: &mut Context<Self>) {
        self._subscriptions
            .push(cx.observe(&sidebar, |_this, _, cx| {
                cx.notify();
            }));
        self._subscriptions
            .push(cx.subscribe(&sidebar, |this, _, event, cx| match event {
                SidebarEvent::SerializeNeeded => {
                    this.serialize(cx);
                }
                SidebarEvent::ActiveSessionChanged => {
                    cx.emit(MultiWorkspaceEvent::SidebarChanged);
                }
            }));
        self.sidebar = Some(Box::new(sidebar));
        cx.emit(MultiWorkspaceEvent::SidebarChanged);
    }

    pub fn sidebar(&self) -> Option<&dyn SidebarHandle> {
        self.sidebar.as_deref()
    }

    pub fn sidebar_handle(&self) -> Option<Box<dyn SidebarHandle>> {
        self.sidebar.as_deref().map(SidebarHandle::clone_handle)
    }

    pub fn set_sidebar_overlay(&mut self, overlay: Option<AnyView>, cx: &mut Context<Self>) {
        self.sidebar_overlay = overlay;
        cx.notify();
    }

    /// Shows the which-key popup for the pending key sequence. It is drawn above the modal layer
    /// instead of in it, so the chord can still complete in an open modal.
    pub fn set_pending_bindings_popup(&mut self, popup: Option<AnyView>, cx: &mut Context<Self>) {
        // Which-key clears the popup on every keystroke that leaves no pending input, and
        // observers of this entity, like the agent panel's terminal notification, react to notify.
        if popup.is_none() && self.pending_bindings_popup.is_none() {
            return;
        }
        self.pending_bindings_popup = popup;
        cx.notify();
    }

    pub fn pending_bindings_popup(&self) -> Option<&AnyView> {
        self.pending_bindings_popup.as_ref()
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_has_notifications(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.has_notifications(cx))
    }

    pub fn is_threads_list_view_active(&self, cx: &App) -> bool {
        self.sidebar
            .as_ref()
            .map_or(false, |s| s.is_threads_list_view_active(cx))
    }

    pub fn multi_workspace_enabled(&self, cx: &App) -> bool {
        !DisableAiSettings::get_global(cx).disable_ai && AgentSettings::get_global(cx).enabled
    }

    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) {
            return;
        }
        if threads_sidebar_in_agent_panel(cx) {
            window.dispatch_action(Box::new(zed_actions::assistant::ToggleFocus), cx);
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn close_sidebar_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) || threads_sidebar_in_agent_panel(cx) {
            return;
        }

        if self.sidebar_open() {
            self.close_sidebar(window, cx);
        }
    }

    pub fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.multi_workspace_enabled(cx) {
            return;
        }
        if threads_sidebar_in_agent_panel(cx) {
            window.dispatch_action(Box::new(zed_actions::assistant::ToggleFocus), cx);
            return;
        }

        if self.sidebar_open() {
            let sidebar_is_focused = self
                .sidebar
                .as_ref()
                .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));

            if sidebar_is_focused {
                self.restore_previous_focus(false, window, cx);
            } else {
                self.previous_focus_handle = window.focused(cx);
                if let Some(sidebar) = &self.sidebar {
                    sidebar.prepare_for_focus(window, cx);
                    sidebar.focus(window, cx);
                }
            }
        } else {
            self.previous_focus_handle = window.focused(cx);
            self.open_sidebar(cx);
            if let Some(sidebar) = &self.sidebar {
                sidebar.prepare_for_focus(window, cx);
                sidebar.focus(window, cx);
            }
        }
    }

    pub fn open_sidebar(&mut self, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "open", side = side);
        self.apply_open_sidebar(cx);
    }

    /// Restores the sidebar to open state from persisted session data without
    /// firing a telemetry event, since this is not a user-initiated action.
    pub(crate) fn restore_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.apply_open_sidebar(cx);
    }

    fn apply_open_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.retain_active_workspace(cx);
        // The list lives in the agent panel then; the unrendered sidebar must not take focus.
        let sidebar_focus_handle = self
            .sidebar
            .as_ref()
            .filter(|_| !threads_sidebar_in_agent_panel(cx))
            .map(|sidebar| sidebar.focus_handle(cx));
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle.clone());
            });
        }
        self.serialize(cx);
        cx.notify();
    }

    pub fn close_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let side = match self.sidebar_side(cx) {
            SidebarSide::Left => "left",
            SidebarSide::Right => "right",
        };
        telemetry::event!("Sidebar Toggled", action = "close", side = side);
        self.sidebar_open = false;
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            workspace.update(cx, |workspace, _cx| {
                workspace.set_sidebar_focus_handle(None);
            });
        }
        let sidebar_has_focus = self
            .sidebar
            .as_ref()
            .is_some_and(|s| s.focus_handle(cx).contains_focused(window, cx));
        if sidebar_has_focus {
            self.restore_previous_focus(true, window, cx);
        } else {
            self.previous_focus_handle.take();
        }
        self.serialize(cx);
        cx.notify();
    }

    fn restore_previous_focus(&mut self, clear: bool, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = if clear {
            self.previous_focus_handle.take()
        } else {
            self.previous_focus_handle.clone()
        };

        match focus_handle.filter(|focus_handle| focus_handle.is_rendered(window)) {
            Some(previous_focus) => previous_focus.focus(window, cx),
            None => self.focus_active_workspace(window, cx),
        }
    }

    pub fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        let Some(window_handle) = window.window_handle().downcast::<Self>() else {
            log::error!("cannot close a window whose root is not a MultiWorkspace");
            return;
        };
        cx.spawn(async move |_, cx| {
            if !crate::prepare_window_to_close(window_handle, CloseIntent::CloseWindow, cx)
                .await
                .context("preparing the window to close")?
            {
                return anyhow::Ok(());
            }

            crate::flush_windows_serialization(&[window_handle], cx).await;

            window_handle
                .update(cx, |_, window, _cx| {
                    window.remove_window();
                })
                .context("removing the closed window")?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn subscribe_to_workspace(
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let project = workspace.read(cx).project().clone();
        cx.subscribe_in(&project, window, {
            let workspace = workspace.downgrade();
            move |this, _project, event, _window, cx| match event {
                project::Event::WorktreePathsChanged { old_worktree_paths } => {
                    if let Some(workspace) = workspace.upgrade() {
                        let host = workspace
                            .read(cx)
                            .project()
                            .read(cx)
                            .remote_connection_options(cx)
                            .cloned();
                        let old_key =
                            ProjectGroupKey::from_worktree_paths(old_worktree_paths, host);
                        this.handle_project_group_key_change(
                            &workspace,
                            &old_key,
                            old_worktree_paths,
                            cx,
                        );
                    }
                }
                _ => {}
            }
        })
        .detach();

        cx.subscribe_in(workspace, window, |this, workspace, event, window, cx| {
            if let WorkspaceEvent::Activate = event {
                this.activate(workspace.clone(), None, window, cx);
            }
        })
        .detach();
    }

    fn handle_project_group_key_change(
        &mut self,
        workspace: &Entity<Workspace>,
        old_key: &ProjectGroupKey,
        old_worktree_paths: &WorktreePaths,
        cx: &mut Context<Self>,
    ) {
        if !self.is_workspace_retained(workspace) {
            return;
        }

        let new_key = workspace.read(cx).project_group_key(cx);
        if new_key.is_empty() {
            return;
        }

        // The Project already emitted WorktreePathsChanged which the
        // sidebar handles for thread migration.
        let project = workspace.read(cx).project().read(cx);
        let new_git_worktree_paths = project.git_worktree_paths(cx);
        let sidebar_retains_old_key = project.is_local()
            && self.sidebar.as_ref().is_some_and(|sidebar| {
                sidebar.retains_project_group(old_worktree_paths, &new_git_worktree_paths, cx)
            });
        self.rekey_project_group(old_key, &new_key, sidebar_retains_old_key, cx);
        self.serialize(cx);
        cx.notify();
    }

    fn held_index(&self, workspace: &Entity<Workspace>) -> Option<usize> {
        self.held
            .iter()
            .position(|held| held.workspace == *workspace)
    }

    pub fn is_workspace_retained(&self, workspace: &Entity<Workspace>) -> bool {
        self.held
            .iter()
            .any(|held| held.pinned && held.workspace == *workspace)
    }

    pub fn active_workspace_has_project(&self, cx: &App) -> bool {
        !self.workspace().read(cx).project_group_key(cx).is_empty()
    }

    pub fn active_workspace_is_retained(&self) -> bool {
        self.held[self.displayed_index()].pinned
    }

    /// The displayed workspace is the most recently activated row.
    fn displayed_index(&self) -> usize {
        self.held
            .iter()
            .enumerate()
            .max_by_key(|(_, held)| held.activated_at)
            .expect("a window always holds at least one workspace")
            .0
    }

    /// Ensures a project group exists for `key`, creating one if needed.
    fn ensure_project_group_state(&mut self, key: ProjectGroupKey) {
        if key.is_empty() {
            return;
        }

        if self.project_groups.iter().any(|group| group.key == key) {
            return;
        }

        self.project_groups.insert(
            0,
            ProjectGroupState {
                key,
                expanded: true,
            },
        );
    }

    /// Transitions a project group from `old_key` to `new_key`.
    ///
    /// On collision (both keys have groups), the active workspace's
    /// Re-keys a project group from `old_key` to `new_key`, handling
    /// collisions. When two groups collide, the active workspace's
    /// group always wins. Otherwise the old key's state is preserved
    /// — it represents the group the user or system just acted on.
    /// The losing group is removed, and the winner is re-keyed in
    /// place to preserve sidebar order.
    fn rekey_project_group(
        &mut self,
        old_key: &ProjectGroupKey,
        new_key: &ProjectGroupKey,
        sidebar_retains_old_key: bool,
        cx: &App,
    ) {
        if old_key == new_key {
            return;
        }

        if new_key.is_empty() {
            return;
        }

        let old_key_exists = self.project_groups.iter().any(|g| g.key == *old_key);
        let new_key_exists = self.project_groups.iter().any(|g| g.key == *new_key);

        if !old_key_exists {
            self.ensure_project_group_state(new_key.clone());
            return;
        }

        // If another retained workspace still has the old key (e.g. a
        // linked worktree workspace), re-create the old group so it
        // remains reachable in the sidebar.
        let other_workspace_needs_old_key = self
            .held
            .iter()
            .any(|held| held.pinned && held.workspace.read(cx).project_group_key(cx) == *old_key);
        if sidebar_retains_old_key && !other_workspace_needs_old_key {
            let old_group = self
                .project_groups
                .iter()
                .enumerate()
                .find(|(_, group)| group.key == *old_key)
                .map(|(index, group)| (index, group.expanded));
            if !new_key_exists && let Some((old_index, expanded)) = old_group {
                self.project_groups.insert(
                    old_index,
                    ProjectGroupState {
                        key: new_key.clone(),
                        expanded,
                    },
                );
            }
            return;
        }

        if new_key_exists {
            let active_key = self.workspace().read(cx).project_group_key(cx);
            if active_key == *new_key {
                self.project_groups.retain(|g| g.key != *old_key);
            } else {
                self.project_groups.retain(|g| g.key != *new_key);
                if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                    group.key = new_key.clone();
                }
            }
        } else {
            if let Some(group) = self.project_groups.iter_mut().find(|g| g.key == *old_key) {
                group.key = new_key.clone();
            }
        }

        if other_workspace_needs_old_key {
            self.ensure_project_group_state(old_key.clone());
        }
    }

    /// Ensures `workspace` has a row in `held`, registering it on first
    /// insert, and returns the row's index.
    fn hold(
        &mut self,
        workspace: Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.held_index(&workspace) {
            return index;
        }
        self.register_workspace(&workspace, window, cx);
        self.held.push(HeldWorkspace {
            workspace,
            pinned: false,
            activated_at: None,
        });
        self.held.len() - 1
    }

    /// Pins the row so the workspace survives navigating away, recording
    /// `group` as the project group it was pinned under. No-op if already
    /// pinned.
    fn pin(&mut self, index: usize, group: ProjectGroupKey, cx: &mut Context<Self>) {
        if self.held[index].pinned {
            return;
        }
        self.held[index].pinned = true;
        self.ensure_project_group_state(group);
        cx.emit(MultiWorkspaceEvent::WorkspaceAdded(
            self.held[index].workspace.clone(),
        ));
    }

    pub(crate) fn activate_provisional_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        provisional_key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let live_key = workspace.read(cx).project_group_key(cx);
        let provisional_key = if provisional_key.matches_identity_and_engine(&live_key) {
            self.rekey_project_group(&provisional_key, &live_key, false, cx);
            live_key
        } else {
            provisional_key
        };
        let index = self.hold(workspace.clone(), window, cx);
        self.pin(index, provisional_key, cx);
        self.activate(workspace, None, window, cx);
    }

    fn register_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        Self::subscribe_to_workspace(workspace, window, cx);
        let weak_self = cx.weak_entity();
        let active_workspace_id = self.active_workspace_id.clone();
        workspace.update(cx, |workspace, cx| {
            workspace.set_multi_workspace(weak_self, active_workspace_id, cx);
        });

        let entity = cx.entity();
        cx.defer({
            let workspace = workspace.clone();
            move |cx| {
                entity.update(cx, |this, cx| {
                    this.sync_sidebar_to_workspace(&workspace, cx);
                })
            }
        });
    }

    pub fn project_group_key_for_workspace(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> ProjectGroupKey {
        workspace.read(cx).project_group_key(cx)
    }

    pub fn restore_project_groups(
        &mut self,
        mut groups: Vec<SerializedProjectGroupState>,
        cx: &mut Context<Self>,
    ) {
        assign_redacted_route_slots(&mut groups);
        let mut saved: Vec<SerializedProjectGroupState> = Vec::new();
        for group in groups {
            if !group.key.is_empty()
                && !saved.iter().any(|other| matches_restored_project_group(&other.key, &group.key))
            {
                saved.push(group);
            }
        }

        let mut candidates: Vec<ProjectGroupKey> = Vec::new();
        for key in self
            .held
            .iter()
            .map(|held| held.workspace.read(cx).project_group_key(cx))
            .chain(self.project_groups.iter().map(|group| group.key.clone()))
        {
            if !candidates.iter().any(|candidate| matches_restored_project_group(candidate, &key)) {
                candidates.push(key);
            }
        }

        let mut claimed = vec![false; candidates.len()];
        let mut restored: Vec<ProjectGroupState> = Vec::new();
        for group in &saved {
            let candidate_index = candidates
                .iter()
                .enumerate()
                .find_map(|(index, candidate)| {
                    (!claimed[index] && matches_restored_project_group(candidate, &group.key))
                        .then_some(index)
                })
                .or_else(|| {
                    // A legacy or renamed placeholder may only migrate when no other route competes.
                    if saved
                        .iter()
                        .filter(|other| matches_endpoint_and_docker_name(&other.key, &group.key))
                        .take(2)
                        .count() != 1
                    {
                        return None;
                    }
                    let mut matches = candidates.iter().enumerate().filter(|(_, candidate)| {
                        matches_endpoint_and_docker_name(candidate, &group.key)
                    });
                    let (index, candidate) = matches.next()?;
                    if matches.next().is_some()
                        || claimed[index]
                        || !can_migrate_restored_project_group(&group.key, candidate)
                        || saved.iter().any(|other| matches_restored_project_group(&other.key, candidate))
                    {
                        return None;
                    }
                    Some(index)
                });
            let key = if let Some(index) = candidate_index {
                claimed[index] = true;
                candidates[index].clone()
            } else {
                group.key.clone()
            };
            restored.push(ProjectGroupState { key, expanded: group.expanded });
        }
        for existing in std::mem::take(&mut self.project_groups) {
            if !restored
                .iter()
                .any(|group| matches_restored_project_group(&group.key, &existing.key))
            {
                restored.push(existing);
            }
        }
        self.project_groups = restored;
    }

    pub fn replace_project_group(
        &mut self,
        old_key: &ProjectGroupKey,
        new_keys: Vec<ProjectGroupKey>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *old_key)
        else {
            return;
        };
        let ProjectGroupState { expanded, .. } = self.project_groups.remove(index);
        for key in new_keys {
            if self.project_groups.iter().all(|group| group.key != key) {
                self.project_groups
                    .insert(index, ProjectGroupState { key, expanded });
                index += 1;
            }
        }
        self.serialize(cx);
        cx.notify();
    }

    pub fn project_group_keys(&self) -> Vec<ProjectGroupKey> {
        self.project_groups
            .iter()
            .map(|group| group.key.clone())
            .collect()
    }

    pub fn project_groups(&self, cx: &App) -> Vec<ProjectGroup> {
        self.project_groups
            .iter()
            .map(|group| ProjectGroup {
                key: group.key.clone(),
                workspaces: self
                    .workspaces_for_project_group(&group.key, cx)
                    .cloned()
                    .collect(),
                expanded: group.expanded,
            })
            .collect()
    }

    pub fn last_active_workspace_for_group(
        &self,
        key: &ProjectGroupKey,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.workspace.read(cx).project_group_key(cx) == *key)
            .filter_map(|held| Some((held.activated_at?, &held.workspace)))
            .max_by_key(|(activated_at, _)| *activated_at)
            .map(|(_, workspace)| workspace.clone())
    }

    pub fn last_active_project_workspace(&self, cx: &App) -> Option<Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| !held.workspace.read(cx).project_group_key(cx).is_empty())
            .filter_map(|held| Some((held.activated_at?, &held.workspace)))
            .max_by_key(|(activated_at, _)| *activated_at)
            .map(|(_, workspace)| workspace.clone())
    }

    pub fn group_state_by_key(&self, key: &ProjectGroupKey) -> Option<&ProjectGroupState> {
        self.project_groups.iter().find(|group| group.key == *key)
    }

    pub fn group_state_by_key_mut(
        &mut self,
        key: &ProjectGroupKey,
    ) -> Option<&mut ProjectGroupState> {
        self.project_groups
            .iter_mut()
            .find(|group| group.key == *key)
    }

    pub fn set_all_groups_expanded(&mut self, expanded: bool) {
        for group in &mut self.project_groups {
            group.expanded = expanded;
        }
    }

    pub fn move_project_group_up(&mut self, key: &ProjectGroupKey, cx: &mut Context<Self>) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index == 0 {
            return false;
        }
        self.project_groups.swap(index - 1, index);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    pub fn move_project_group_down(
        &mut self,
        key: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(index) = self
            .project_groups
            .iter()
            .position(|group| group.key == *key)
        else {
            return false;
        };
        if index + 1 >= self.project_groups.len() {
            return false;
        }
        self.project_groups.swap(index, index + 1);
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
        true
    }

    pub fn workspaces_for_project_group<'a>(
        &'a self,
        key: &'a ProjectGroupKey,
        cx: &'a App,
    ) -> impl Iterator<Item = &'a Entity<Workspace>> {
        self.held
            .iter()
            .filter(|held| held.pinned)
            .map(|held| &held.workspace)
            .filter(move |workspace| workspace.read(cx).project_group_key(cx) == *key)
    }

    pub fn remove_project_group(
        &mut self,
        group_key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        // Include the displayed workspace without changing retention before
        // consent. A cancelled close must not turn a transient view persistent.
        let active_workspace = self.workspace().clone();
        let mut workspaces = self
            .workspaces_for_project_group(group_key, cx)
            .cloned()
            .collect::<Vec<_>>();
        if active_workspace.read(cx).project_group_key(cx) == *group_key
            && !workspaces.contains(&active_workspace)
        {
            workspaces.push(active_workspace);
        }

        if workspaces.is_empty() {
            let previous_group_count = self.project_groups.len();
            self.project_groups.retain(|group| group.key != *group_key);
            if self.project_groups.len() != previous_group_count {
                cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
                self.serialize(cx);
                cx.notify();
                return Task::ready(Ok(true));
            }
            return Task::ready(Ok(false));
        }

        self.remove(workspaces, RemovalIntent::CloseProject, window, cx)
    }

    /// Returns the nearest retained workspace outside the project group at
    /// `group_index`.
    ///
    /// Searches project groups by increasing distance, preferring the following
    /// group over the preceding group at equal distances. Within each group,
    /// prefers its last active workspace before falling back to any retained
    /// workspace. Workspaces in `excluded_workspaces` are ignored by both
    /// lookups.
    ///
    /// The `group_index` must identify a project group that is still present in
    /// [`Self::project_groups`].
    /// The keys of the other project groups, nearest first, preferring the
    /// following group over the preceding group at equal distances. Without an
    /// index, every group key in display order.
    fn neighbor_group_keys(&self, group_index: Option<usize>) -> Vec<ProjectGroupKey> {
        let Some(index) = group_index else {
            return self
                .project_groups
                .iter()
                .map(|group| group.key.clone())
                .collect();
        };

        (1..self.project_groups.len())
            .flat_map(|distance| [index.checked_add(distance), index.checked_sub(distance)])
            .flatten()
            .filter_map(|index| self.project_groups.get(index))
            .map(|group| group.key.clone())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn nearest_retained_workspace(
        &self,
        group_index: usize,
        excluded_workspaces: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.neighbor_group_keys(Some(group_index))
            .into_iter()
            .find_map(|key| self.live_member_for_group(&key, excluded_workspaces, cx))
    }

    /// Goes through sqlite: serialize -> close -> open new window
    /// This avoids issues with pending tasks having the wrong window
    pub fn open_project_group_in_new_window(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let paths: Vec<PathBuf> = key.path_list().ordered_paths().cloned().collect();
        if paths.is_empty() {
            return Task::ready(Ok(()));
        }

        let app_state = self.workspace().read(cx).app_state().clone();

        let workspaces: Vec<_> = self
            .workspaces_for_project_group(key, cx)
            .cloned()
            .collect();
        let mut serialization_tasks = Vec::new();
        for workspace in &workspaces {
            serialization_tasks.push(workspace.update(cx, |workspace, inner_cx| {
                workspace.flush_serialization(window, inner_cx)
            }));
        }

        let remove_task = self.remove_project_group(key, window, cx);

        cx.spawn(async move |_this, cx| {
            futures::future::join_all(serialization_tasks).await;

            let removed = remove_task.await?;
            if !removed {
                return Ok(());
            }

            cx.update(|cx| {
                Workspace::new_local(paths, app_state, None, None, None, OpenMode::NewWindow, cx)
            })
            .await?;

            Ok(())
        })
    }

    /// Finds an existing workspace whose root paths and host exactly match.
    pub fn workspace_for_paths(
        &self,
        path_list: &PathList,
        host: Option<&RemoteConnectionOptions>,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.workspaces()
            .find(|workspace| {
                let workspace = workspace.read(cx);
                workspace.project().read(cx).remote_connection_options(cx) == host
                    && PathList::new(&workspace.root_paths(cx)) == *path_list
            })
            .cloned()
    }

    /// Finds an existing workspace whose paths match, or creates a new one.
    ///
    /// For local projects (`host` is `None`), this delegates to
    /// [`Self::find_or_create_local_workspace`]. For remote projects, it
    /// tries an exact path match and, if no existing workspace is found,
    /// calls `connect_remote` to establish a connection and creates a new
    /// remote workspace.
    ///
    /// The `connect_remote` closure is responsible for any user-facing
    /// connection UI (e.g. password prompts). It receives the connection
    /// options and should return a [`Task`] that resolves to the
    /// [`RemoteClient`] session, or `None` if the connection was
    /// cancelled. The closure is called synchronously, if needed.
    pub fn find_or_create_workspace(
        &mut self,
        paths: PathList,
        host: Option<RemoteConnectionOptions>,
        provisional_project_group_key: Option<ProjectGroupKey>,
        connect_remote: impl FnOnce(
            RemoteConnectionOptions,
            &mut Window,
            &mut Context<Self>,
        ) -> Task<Result<Option<Entity<remote::RemoteClient>>>>,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        let Some(connection_options) = host else {
            return self.find_or_create_local_workspace(
                paths,
                provisional_project_group_key,
                init,
                open_mode,
                source_workspace,
                window,
                cx,
            );
        };

        if let Some(workspace) = self.workspace_for_paths(&paths, Some(&connection_options), cx) {
            self.activate(workspace.clone(), source_workspace, window, cx);
            return Task::ready(Ok(workspace));
        }

        let app_state = self.workspace().read(cx).app_state().clone();
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        let connect_task = connect_remote(connection_options.clone(), window, cx);
        let paths_vec = paths.paths().to_vec();

        cx.spawn(async move |_this, cx| {
            let session = connect_task
                .await?
                .ok_or_else(|| anyhow::anyhow!("Remote connection was cancelled"))?;

            let new_project = cx.update(|cx| {
                Project::remote(
                    session,
                    app_state.client.clone(),
                    app_state.managed_resources.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                )
            });

            let effective_paths_vec =
                if let Some(project_group) = provisional_project_group_key.as_ref() {
                    let resolve_tasks = cx.update(|cx| {
                        let project = new_project.read(cx);
                        paths_vec
                            .iter()
                            .map(|path| {
                                project.host_path_is_dir(path.as_path(), cx).unwrap_or_else(|| {
                                    Task::ready(Err(anyhow::anyhow!(
                                        "cannot inspect remote path {path:?}"
                                    )))
                                })
                            })
                            .collect::<Vec<_>>()
                    });
                    let resolved = futures::future::join_all(resolve_tasks)
                        .await
                        .into_iter()
                        .collect::<Result<Vec<_>>>()?;
                    let all_paths_missing = !paths_vec.is_empty() && resolved.iter().all(Option::is_none);
                    if all_paths_missing {
                        project_group.path_list().paths().to_vec()
                    } else {
                        paths_vec
                    }
                } else {
                    paths_vec
                };

            let window_handle =
                window_handle.ok_or_else(|| anyhow::anyhow!("Window is not a MultiWorkspace"))?;

            let (workspace, _items) = open_remote_project_with_existing_connection(
                connection_options,
                new_project,
                effective_paths_vec,
                app_state,
                window_handle,
                provisional_project_group_key,
                source_workspace,
                cx,
            )
            .await?;

            window_handle.update(cx, |multi_workspace, window, cx| {
                multi_workspace.add(workspace.clone(), window, cx);
                workspace
            })
        })
    }

    /// Finds an existing local workspace whose root paths exactly match.
    pub fn local_workspace_for_paths(
        &self,
        path_list: &PathList,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.workspaces()
            .find(|workspace| {
                let workspace = workspace.read(cx);
                workspace.project().read(cx).is_local()
                    && PathList::new(&workspace.root_paths(cx)) == *path_list
            })
            .cloned()
    }

    pub(crate) fn local_workspace_for_paths_excluding(
        &self,
        path_list: &PathList,
        exclude_workspace_id: EntityId,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.workspaces()
            .find(|workspace| {
                if workspace.entity_id() == exclude_workspace_id {
                    return false;
                }
                let workspace = workspace.read(cx);
                workspace.project().read(cx).is_local()
                    && PathList::new(&workspace.root_paths(cx)) == *path_list
            })
            .cloned()
    }

    /// Finds an existing workspace in this multi-workspace whose paths match,
    /// or creates a new one (deserializing its saved state from the database).
    /// Never searches other windows or matches workspaces with a superset of
    /// the requested paths.
    pub fn find_or_create_local_workspace(
        &mut self,
        path_list: PathList,
        project_group: Option<ProjectGroupKey>,
        init: Option<Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + Send>>,
        open_mode: OpenMode,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if let Some(workspace) = self.local_workspace_for_paths(&path_list, cx) {
            self.activate(workspace.clone(), source_workspace, window, cx);
            return Task::ready(Ok(workspace));
        }

        let paths = path_list.paths().to_vec();
        let app_state = self.workspace().read(cx).app_state().clone();
        let requesting_window = window.window_handle().downcast::<MultiWorkspace>();
        let fs = <dyn Fs>::global(cx);

        cx.spawn(async move |_this, cx| {
            let effective_path_list = if let Some(project_group) = project_group {
                let metadata_tasks: Vec<_> = paths
                    .iter()
                    .map(|path| fs.metadata(path.as_path()))
                    .collect();
                let metadata_results = futures::future::join_all(metadata_tasks).await;
                // Only fall back when every path is definitely absent; real
                // filesystem errors should not be treated as "missing".
                let all_paths_missing = !paths.is_empty()
                    && metadata_results
                        .into_iter()
                        // Ok(None) means the path is definitely absent
                        .all(|result| matches!(result, Ok(None)));

                if all_paths_missing {
                    project_group.path_list().clone()
                } else {
                    PathList::new(&paths)
                }
            } else {
                PathList::new(&paths)
            };

            if let Some(requesting_window) = requesting_window
                && let Some(workspace) = requesting_window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace
                            .local_workspace_for_paths(&effective_path_list, cx)
                            .inspect(|workspace| {
                                multi_workspace.activate(
                                    workspace.clone(),
                                    source_workspace.clone(),
                                    window,
                                    cx,
                                );
                            })
                    })
                    .ok()
                    .flatten()
            {
                return Ok(workspace);
            }

            let result = cx
                .update(|cx| {
                    Workspace::new_local(
                        effective_path_list.paths().to_vec(),
                        app_state,
                        requesting_window,
                        None,
                        init,
                        open_mode,
                        cx,
                    )
                })
                .await?;
            Ok(result.workspace)
        })
    }

    pub fn workspace(&self) -> &Entity<Workspace> {
        &self.held[self.displayed_index()].workspace
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &Entity<Workspace>> {
        self.held.iter().map(|held| &held.workspace)
    }

    /// Adds a workspace to this window as persistent without changing which
    /// workspace is active. Unlike `activate()`, this always inserts into the
    /// persistent list regardless of sidebar state — it's used for system-
    /// initiated additions like deserialization and worktree discovery.
    pub fn add(&mut self, workspace: Entity<Workspace>, window: &Window, cx: &mut Context<Self>) {
        if self.is_workspace_retained(&workspace) {
            return;
        }
        let key = workspace.read(cx).project_group_key(cx);
        let index = self.hold(workspace, window, cx);
        self.pin(index, key, cx);
        telemetry::event!(
            "Workspace Added",
            workspace_count = self.held.iter().filter(|held| held.pinned).count()
        );
        cx.notify();
    }

    /// Ensures the workspace is in the multiworkspace and makes it the active one.
    pub fn activate(
        &mut self,
        workspace: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_internal(workspace, source_workspace, false, window, cx);
    }

    /// Replaces the displayed workspace without retaining the disconnected origin.
    /// Used when a reconnect must preserve the origin workspace's database identity.
    pub(crate) fn replace_active_workspace(
        &mut self,
        workspace: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_active_workspace = self.workspace().clone();
        if old_active_workspace == workspace {
            self.focus_active_workspace(window, cx);
            return;
        }

        let old_active_was_retained = self.active_workspace_is_retained();
        let old_key = old_active_workspace.read(cx).project_group_key(cx);
        let old_id = old_active_workspace.read(cx).database_id();
        let new_id = workspace.read(cx).database_id();

        self.activate_internal(workspace.clone(), source_workspace, true, window, cx);

        if old_active_was_retained {
            let new_key = workspace.read(cx).project_group_key(cx);
            if let Some(index) = self.held_index(&workspace) {
                self.pin(index, new_key, cx);
            }
        }

        let new_key = workspace.read(cx).project_group_key(cx);
        // Drop the replaced workspace first, so that it cannot keep its own old group alive.
        if let Some(index) = self.held_index(&old_active_workspace) {
            assert_ne!(index, self.displayed_index());
            self.held.remove(index);
        }
        if (old_active_was_retained || self.multi_workspace_enabled(cx))
            && old_key.matches_identity_and_engine(&new_key)
        {
            self.rekey_project_group(&old_key, &new_key, false, cx);
        }
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(old_active_workspace.entity_id()));
        old_active_workspace.update(cx, |workspace, _cx| workspace.clear_serialization_for_detach());

        if let Some(old_id) = old_id
            && Some(old_id) != new_id
        {
            let db = crate::persistence::WorkspaceDb::global(cx);
            self.pending_removal_tasks.retain(|task| !task.is_ready());
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    db.set_session_binding(old_id, None, None).await.log_err();
                }));
        }

        self.serialize(cx);
        cx.notify();
    }

    fn activate_internal(
        &mut self,
        workspace: Entity<Workspace>,
        source_workspace: Option<WeakEntity<Workspace>>,
        removing_old_workspace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace() == &workspace {
            self.focus_active_workspace(window, cx);
            return;
        }

        let old_active_workspace = self.workspace().clone();
        let old_active_was_retained = self.active_workspace_is_retained();
        let should_retain_workspaces = self.multi_workspace_enabled(cx);

        if should_retain_workspaces && !removing_old_workspace && !old_active_was_retained {
            let key = old_active_workspace.read(cx).project_group_key(cx);
            let index = self.hold(old_active_workspace.clone(), window, cx);
            self.pin(index, key, cx);
        }

        let displayed = self.hold(workspace.clone(), window, cx);
        if should_retain_workspaces {
            let key = workspace.read(cx).project_group_key(cx);
            self.pin(displayed, key, cx);
        }

        // Publish the new active workspace before anyone reads the shared cell
        // to decide who owns the window chrome.
        self.active_workspace_id.set(workspace.entity_id());

        let stamp = self
            .held
            .iter()
            .filter_map(|held| held.activated_at)
            .max()
            .map_or(0, |max| max + 1);
        self.held[displayed].activated_at = Some(stamp);

        if !should_retain_workspaces && !removing_old_workspace && !old_active_was_retained {
            self.detach_workspace(&old_active_workspace, cx);
        }

        // The platform window is shared across all workspaces in this window.
        // The previously-active workspace left the title and edited indicator
        // reflecting its own state, so re-apply them from the newly-active
        // workspace.
        workspace.update(cx, |workspace, cx| {
            workspace.refresh_window_state(window, cx);
        });

        cx.emit(MultiWorkspaceEvent::ActiveWorkspaceChanged { source_workspace });
        self.serialize(cx);
        self.focus_active_workspace(window, cx);
        cx.notify();
    }

    pub(crate) fn retain_active_workspace_with_key(
        &mut self,
        key: ProjectGroupKey,
        cx: &mut Context<Self>,
    ) {
        let index = self.displayed_index();
        if self.held[index].pinned || key.is_empty() {
            return;
        }
        self.pin(index, key, cx);
        self.serialize(cx);
        cx.notify();
    }

    /// Promotes the currently active workspace to persistent if it is
    /// transient, so it is retained across workspace switches even when
    /// the sidebar is closed. No-op if the workspace is already persistent.
    pub fn retain_active_workspace(&mut self, cx: &mut Context<Self>) {
        let index = self.displayed_index();
        if self.held[index].pinned {
            return;
        }
        let key = self.held[index].workspace.read(cx).project_group_key(cx);
        self.pin(index, key, cx);
        self.serialize(cx);
        cx.notify();
    }

    /// Collapses to a single workspace, discarding all groups.
    /// Used when multi-workspace is disabled by settings.
    fn collapse_to_single_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_open {
            self.close_sidebar(window, cx);
        }

        let displayed_workspace = self.workspace().clone();
        for workspace in self.workspaces().cloned().collect::<Vec<_>>() {
            if workspace != displayed_workspace {
                self.detach_workspace(&workspace, cx);
            }
        }

        for held in &mut self.held {
            held.pinned = false;
        }
        self.project_groups.clear();
        cx.notify();
    }

    /// Soft-detaches a non-displayed disconnected workspace while keeping its
    /// project group row intact so its session chips remain reachable in a
    /// dormant `Closed` state and reopen cleanly over the pooled connection.
    pub fn hibernate_disconnected_workspace(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if workspace == self.workspace() || !self.is_workspace_retained(workspace) {
            return false;
        }
        if workspace.read(cx).project_group_key(cx).is_empty() {
            return false;
        }
        let snapshot = workspace.update(cx, |workspace, cx| {
            workspace.serialize_detached_workspace(window, cx)
        });
        let _ = self.detach_workspace_internal(workspace, Some(snapshot), cx);
        self.serialize(cx);
        cx.notify();
        true
    }

    /// Detaches a workspace: clears session state, DB binding, cached
    /// group key, and emits `WorkspaceRemoved`. The DB row is preserved
    /// so the workspace still appears in the recent-projects list.
    fn detach_workspace(&mut self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        let _ = self.detach_workspace_internal(workspace, None, cx);
    }

    fn detach_workspace_internal(
        &mut self,
        workspace: &Entity<Workspace>,
        snapshot: Option<Task<()>>,
        cx: &mut Context<Self>,
    ) -> Option<Shared<Task<()>>> {
        if let Some(index) = self.held_index(workspace) {
            assert_ne!(
                index,
                self.displayed_index(),
                "the displayed workspace must be re-pointed before it is detached"
            );
            self.held.remove(index);
        }
        cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(workspace.entity_id()));
        if snapshot.is_none() {
            workspace.update(cx, |workspace, _cx| {
                workspace.clear_serialization_for_detach()
            });
        }
        let workspace_id = workspace.read(cx).database_id()?;
        self.pending_removal_tasks.retain(|task| !task.is_ready());
        if let Some(snapshot) = snapshot {
            let snapshot = snapshot.shared();
            let pending_snapshot = snapshot.clone();
            self.pending_removal_tasks
                .push(cx.background_spawn(async move { pending_snapshot.await }));
            Some(snapshot)
        } else {
            let db = crate::persistence::WorkspaceDb::global(cx);
            self.pending_removal_tasks
                .push(cx.background_spawn(async move {
                    db.set_session_binding(workspace_id, None, None)
                        .await
                        .log_err();
                }));
            None
        }
    }

    fn sync_sidebar_to_workspace(&self, workspace: &Entity<Workspace>, cx: &mut Context<Self>) {
        if self.sidebar_render_state(cx).open {
            let sidebar_focus_handle = self.sidebar.as_ref().map(|s| s.focus_handle(cx));
            workspace.update(cx, |workspace, _| {
                workspace.set_sidebar_focus_handle(sidebar_focus_handle);
            });
        }
    }

    pub fn serialize(&mut self, cx: &mut Context<Self>) {
        self._serialize_task = Some(cx.spawn(async move |this, cx| {
            let Ok(task) = this.update(cx, |this, cx| this.serialize_now(cx)) else {
                return;
            };
            task.await;
        }));
    }

    fn serialize_now(&mut self, cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let state = MultiWorkspaceState {
            active_workspace_id: self.workspace().read(cx).database_id(),
            project_groups: self
                .project_groups
                .iter()
                .map(|group| {
                    crate::persistence::model::SerializedProjectGroup::from_group(
                        &group.key,
                        group.expanded,
                        self.workspaces_for_project_group(&group.key, cx).next().is_some(),
                    )
                })
                .collect::<Vec<_>>(),
            sidebar_open: self.sidebar_open,
            sidebar_state: self.sidebar.as_ref().and_then(|s| s.serialized_state(cx)),
        };
        let window_id = self.window_id;
        let kvp = db::kvp::KeyValueStore::global(cx);
        async move {
            crate::persistence::write_multi_workspace_state(&kvp, window_id, state).await;
        }
    }

    /// Used by the quit handler to ensure pending DB writes
    /// complete before the process exits.
    pub fn flush_serialization(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self._serialize_task.take();
        let serialization = self.serialize_now(cx);
        cx.spawn(async move |_, _| serialization.await)
    }

    pub fn flush_pending_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        let mut tasks = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |workspace, cx| {
                workspace.flush_serialization(window, cx)
            }));
        }
        tasks.append(&mut self.take_pending_removal_tasks());
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    pub fn focus_active_workspace(&self, window: &mut Window, cx: &mut App) {
        let focus_handle = self.workspace().read(cx).fallback_focus_handle(window, cx);
        window.focus(&focus_handle, cx);
    }

    pub fn panel<T: Panel>(&self, cx: &App) -> Option<Entity<T>> {
        self.workspace().read(cx).panel::<T>(cx)
    }

    pub fn active_modal<V: ManagedView + 'static>(&self, cx: &App) -> Option<Entity<V>> {
        self.workspace().read(cx).active_modal::<V>(cx)
    }

    pub fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.add_panel(panel, window, cx);
        });
    }

    pub fn focus_panel<T: Panel>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<T>> {
        self.workspace()
            .update(cx, |workspace, cx| workspace.focus_panel::<T>(window, cx))
    }

    // used in a test
    pub fn toggle_modal<V: ModalView, B>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        build: B,
    ) where
        B: FnOnce(&mut Window, &mut gpui::Context<V>) -> V,
    {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, build);
        });
    }

    pub fn toggle_dock(
        &mut self,
        dock_side: DockPosition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace().update(cx, |workspace, cx| {
            workspace.toggle_dock(dock_side, window, cx);
        });
    }

    pub fn active_item_as<I: 'static>(&self, cx: &App) -> Option<Entity<I>> {
        self.workspace().read(cx).active_item_as::<I>(cx)
    }

    pub fn items_of_type<'a, T: Item>(
        &'a self,
        cx: &'a App,
    ) -> impl 'a + Iterator<Item = Entity<T>> {
        self.workspace().read(cx).items_of_type::<T>(cx)
    }

    pub fn database_id(&self, cx: &App) -> Option<WorkspaceId> {
        self.workspace().read(cx).database_id()
    }

    pub fn take_pending_removal_tasks(&mut self) -> Vec<Task<()>> {
        let tasks: Vec<Task<()>> = std::mem::take(&mut self.pending_removal_tasks)
            .into_iter()
            .filter(|task| !task.is_ready())
            .collect();
        tasks
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_expand_all_groups(&mut self) {
        self.set_all_groups_expanded(true);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn assert_project_group_key_integrity(&self, cx: &App) -> anyhow::Result<()> {
        let mut retained_ids: collections::HashSet<EntityId> = Default::default();
        for workspace in self
            .held
            .iter()
            .filter(|held| held.pinned)
            .map(|held| &held.workspace)
        {
            anyhow::ensure!(
                retained_ids.insert(workspace.entity_id()),
                "workspace {:?} is retained more than once",
                workspace.entity_id(),
            );

            let live_key = workspace.read(cx).project_group_key(cx);
            // pin may retain a rootless local workspace, while
            // ensure_project_group_state deliberately omits empty keys.
            if live_key.is_empty() {
                continue;
            }
            anyhow::ensure!(
                self.project_groups
                    .iter()
                    .any(|group| group.key == live_key),
                "workspace {:?} has live key {:?} but no project-group metadata",
                workspace.entity_id(),
                live_key,
            );
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_random_database_id(&mut self, cx: &mut Context<Self>) {
        self.workspace().update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = cx.new(|cx| Workspace::test_new(project, window, cx));
        Self::new(workspace, window, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_workspace(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Workspace> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let workspace = if std::sync::Arc::ptr_eq(&project.read(cx).client(), &app_state.client) {
            // One client owns one WorkspaceStore (and one Follow handler), as
            // in production. Reusing that client must reuse its application state.
            cx.new(|cx| Workspace::new(None, project, app_state, window, cx))
        } else {
            cx.new(|cx| Workspace::test_new(project, window, cx))
        };
        self.activate(workspace.clone(), None, window, cx);
        workspace
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_add_project_group(&mut self, group: ProjectGroup) {
        self.project_groups.push(ProjectGroupState {
            key: group.key,
            expanded: group.expanded,
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_test_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let app_state = self.workspace().read(cx).app_state().clone();
        let project = Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        );
        let new_workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        self.activate(new_workspace.clone(), None, window, cx);

        let weak_workspace = new_workspace.downgrade();
        let db = crate::persistence::WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            let workspace_id = db.next_id().await.unwrap();
            let workspace = weak_workspace.upgrade().unwrap();
            let task: Task<()> = this
                .update_in(cx, |this, window, cx| {
                    let session_id = workspace.read(cx).session_id();
                    let window_id = window.window_handle().window_id().as_u64();
                    workspace.update(cx, |workspace, _cx| {
                        workspace.set_database_id(workspace_id);
                    });
                    this.serialize(cx);
                    let db = db.clone();
                    cx.background_spawn(async move {
                        db.set_session_binding(workspace_id, session_id, Some(window_id))
                            .await
                            .log_err();
                    })
                })
                .unwrap();
            task.await
        })
    }

    /// Assigns random database IDs to all retained workspaces, flushes
    /// workspace serialization (SQLite) and multi-workspace state (KVP),
    /// and writes session bindings so the serialized data can be read
    /// back by `last_session_workspace_locations` +
    /// `read_serialized_multi_workspaces`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn flush_all_serialization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Task<()>> {
        for workspace in self.workspaces() {
            workspace.update(cx, |ws, _cx| {
                if ws.database_id().is_none() {
                    ws.set_random_database_id();
                }
            });
        }

        let session_id = self.workspace().read(cx).session_id();
        let window_id_u64 = window.window_handle().window_id().as_u64();

        let mut tasks: Vec<Task<()>> = Vec::new();
        for workspace in self.workspaces() {
            tasks.push(workspace.update(cx, |ws, cx| ws.flush_serialization(window, cx)));
            if let Some(db_id) = workspace.read(cx).database_id() {
                let db = crate::persistence::WorkspaceDb::global(cx);
                let session_id = session_id.clone();
                tasks.push(cx.background_spawn(async move {
                    db.set_session_binding(db_id, session_id, Some(window_id_u64))
                        .await
                        .log_err();
                }));
            }
        }
        tasks.push(self.flush_serialization(cx));
        tasks
    }

    /// The best replacement candidate within one project group: its most
    /// recently displayed member, else its first pinned member, skipping
    /// `excluding` and disconnected projects.
    fn live_member_for_group(
        &self,
        key: &ProjectGroupKey,
        excluding: &[Entity<Workspace>],
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        let available = |workspace: &Entity<Workspace>| {
            !excluding.contains(workspace)
                && !workspace.read(cx).project().read(cx).is_disconnected(cx)
        };
        self.last_active_workspace_for_group(key, cx)
            .filter(&available)
            .or_else(|| {
                self.held
                    .iter()
                    .filter(|held| held.pinned)
                    .map(|held| held.workspace.clone())
                    .filter(|workspace| workspace.read(cx).project_group_key(cx) == *key)
                    .find(available)
            })
    }

    /// Removes one or more workspaces from this multi-workspace.
    ///
    /// Every workspace is first asked for consent (save prompts); no state
    /// changes until all consent. The rows are then deleted and, when the
    /// displayed workspace was among them, a replacement is chosen from what
    /// remains: another workspace in the same project, then a workspace in the
    /// nearest neighboring project, then an empty workspace. When the intent is
    /// `KeepProject` and the project has no other workspace, its root worktrees
    /// are reopened afterwards; the same applies to the adjacent local project
    /// when nothing at all remains.
    ///
    /// Returns `true` if any workspaces were actually removed.
    pub fn remove(
        &mut self,
        workspaces: impl IntoIterator<Item = Entity<Workspace>>,
        intent: RemovalIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        self.remove_with_pre_remove(workspaces, intent, async |_, _| Ok(true), window, cx)
    }

    pub fn remove_with_pre_remove(
        &mut self,
        workspaces: impl IntoIterator<Item = Entity<Workspace>>,
        intent: RemovalIntent,
        before_remove: impl AsyncFnOnce(
            &mut gpui::AsyncWindowContext,
            Rc<dyn Fn(&App) -> bool>,
        ) -> Result<bool>
        + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>> {
        self.remove_with_detach_check(
            workspaces,
            intent,
            before_remove,
            |_| Some(|_: &mut Window, _: &mut App| false),
            window,
            cx,
        )
    }

    /// Checks caller-owned state in the same update as the detach. The
    /// returned callback runs after detachment and may select a replacement.
    pub fn remove_with_detach_check<AfterDetach>(
        &mut self,
        workspaces: impl IntoIterator<Item = Entity<Workspace>>,
        intent: RemovalIntent,
        before_remove: impl AsyncFnOnce(
            &mut gpui::AsyncWindowContext,
            Rc<dyn Fn(&App) -> bool>,
        ) -> Result<bool>
        + 'static,
        prepare_detach: impl FnOnce(&App) -> Option<AfterDetach> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool>>
    where
        AfterDetach: FnOnce(&mut Window, &mut App) -> bool + 'static,
    {
        let workspaces: Vec<_> = workspaces.into_iter().collect();

        if workspaces.is_empty() {
            return Task::ready(Ok(false));
        }

        let visible_worktrees = |project: &Entity<Project>, cx: &App| {
            project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| {
                    let worktree = worktree.read(cx);
                    (worktree.id(), worktree.abs_path())
                })
                .collect::<collections::HashSet<_>>()
        };
        let mut projects = workspaces
            .iter()
            .map(|workspace| {
                let project = workspace.read(cx).project().clone();
                let worktrees = visible_worktrees(&project, cx);
                (workspace.clone(), project, worktrees)
            })
            .collect::<Vec<_>>();

        // Record the neighborhood as the user sees it before asynchronous
        // consent; other project rows may change while a prompt is pending.
        let neighborhood = |this: &Self, cx: &App| {
            let group_key = this.workspace().read(cx).project_group_key(cx);
            let group_index = this
                .project_groups
                .iter()
                .position(|group| group.key == group_key);
            let neighbor_keys = this.neighbor_group_keys(group_index);
            let adjacent_key = group_index.and_then(|index| {
                this.project_groups
                    .get(index + 1)
                    .or_else(|| {
                        index
                            .checked_sub(1)
                            .and_then(|previous| this.project_groups.get(previous))
                    })
                    .map(|group| group.key.clone())
            });
            (group_key, neighbor_keys, adjacent_key)
        };
        let original_neighborhood = neighborhood(self, cx);
        let active_selection = |this: &Self| {
            let active = &this.held[this.displayed_index()];
            (active.workspace.clone(), active.activated_at)
        };

        cx.spawn_in(window, async move |this, cx| {
            let membership = |workspace: &Entity<Workspace>, cx: &App| {
                workspace
                    .read(cx)
                    .panes()
                    .iter()
                    .flat_map(|pane| {
                        let pane_id = pane.entity_id();
                        pane.read(cx)
                            .items()
                            .map(move |item| (pane_id, item.item_id()))
                    })
                    .collect::<collections::HashSet<_>>()
            };
            let (mut guard, mut expected_membership) = cx.update(|window, cx| {
                let items = workspaces
                    .iter()
                    .flat_map(|workspace| workspace.read(cx).items(cx))
                    .map(|item| item.boxed_clone())
                    .collect();
                let expected_membership = workspaces
                    .iter()
                    .map(|workspace| (workspace.clone(), membership(workspace, cx)))
                    .collect::<Vec<_>>();
                (ItemCloseGuard::new(items, window, cx), expected_membership)
            })?;
            // Ask every workspace for consent before changing retention or session bindings.
            for ((workspace, expected), (_, _, worktrees)) in
                expected_membership.iter_mut().zip(&mut projects)
            {
                let close_save_receipts = Rc::new(RefCell::new(CloseSaveReceipts::default()));
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_remove(close_save_receipts.clone(), window, cx)
                    })?
                    .await?;

                let receipts = close_save_receipts.take();
                if !should_continue
                    || !receipts.deleted_tabs
                        .iter()
                        .all(|receipt| expected.remove(&(receipt.pane_id, receipt.item_id)))
                {
                    return Ok(false);
                }
                // Only the single-file worktree created by the approved Save As
                // joins the original roots. Other root changes still veto removal.
                worktrees.extend(receipts.save_as_roots);
            }

            let item_membership_matches = move |cx: &App| {
                expected_membership
                    .iter()
                    .all(|(workspace, expected)| membership(workspace, cx) == *expected)
            };
            if !gpui::AsyncApp::update(cx, |cx| {
                item_membership_matches(cx) && guard.accept_consent(cx)
            }) {
                return Ok(false);
            }

            let workspaces_unchanged: Rc<dyn Fn(&App) -> bool> = Rc::new(move |cx| {
                !guard.changed(cx)
                    && item_membership_matches(cx)
                    && projects.iter().all(|(workspace, project, worktrees)| {
                        workspace.read(cx).project() == project
                            && visible_worktrees(project, cx) == *worktrees
                    })
            });
            let selection_after_consent = this.read_with(cx, |this, _| active_selection(this))?;
            if !before_remove(cx, workspaces_unchanged.clone()).await? {
                return Ok(false);
            }

            // Edit phase: one synchronous update. Delete the rows, then pick
            // the replacement from the rows that actually remain.
            let detach = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                if workspaces
                    .iter()
                    .any(|workspace| this.held_index(workspace).is_none())
                {
                    return (false, None, Vec::new(), None);
                }
                let mut removed_any = false;
                let displayed_workspace = this.workspace().clone();
                let (group_key, neighbor_keys, adjacent_key) =
                    if active_selection(this) == selection_after_consent {
                        original_neighborhood
                    } else {
                        neighborhood(this, cx)
                    };
                let mut snapshots = Vec::new();

                // wait for should_continue to be true before removing project groups
                if intent == RemovalIntent::CloseProject {
                    let workspace_to_delete_keys: collections::HashSet<_> = workspaces
                        .iter()
                        .map(|workspace| workspace.read(cx).project_group_key(cx))
                        .collect();
                    let retained_group_keys: collections::HashSet<_> = this
                        .held
                        .iter()
                        .filter(|held| held.pinned)
                        .map(|held| &held.workspace)
                        .filter(|workspace| !workspaces.contains(workspace))
                        .map(|workspace| workspace.read(cx).project_group_key(cx))
                        .collect();

                    this.project_groups.retain(|group| {
                        !workspace_to_delete_keys.contains(&group.key)
                            || retained_group_keys.contains(&group.key)
                    });
                    cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
                }

                for workspace in &workspaces {
                    if *workspace == displayed_workspace {
                        continue;
                    }
                    if this.held_index(workspace).is_some() {
                        let snapshot = workspace.update(cx, |workspace, cx| {
                            workspace.serialize_detached_workspace(window, cx)
                        });
                        snapshots.extend(this.detach_workspace_internal(
                            workspace,
                            Some(snapshot),
                            cx,
                        ));
                        removed_any = true;
                    }
                }

                let mut reopen_key = None;
                if workspaces.contains(&displayed_workspace) {
                    let doomed = std::slice::from_ref(&displayed_workspace);

                    let same_group = this
                        .held
                        .iter()
                        .filter(|held| held.pinned && held.workspace != displayed_workspace)
                        .map(|held| held.workspace.clone())
                        .find(|workspace| workspace.read(cx).project_group_key(cx) == group_key);
                    if intent == RemovalIntent::KeepProject
                        && same_group.is_none()
                        && group_key.host().is_none()
                        && !group_key.path_list().is_empty()
                    {
                        reopen_key = Some(group_key.clone());
                    }

                    let replacement = same_group
                        .or_else(|| {
                            neighbor_keys
                                .iter()
                                .find_map(|key| this.live_member_for_group(key, doomed, cx))
                        })
                        .unwrap_or_else(|| {
                            if reopen_key.is_none() {
                                reopen_key = adjacent_key.clone().filter(|key| {
                                    key.host().is_none() && !key.path_list().is_empty()
                                });
                            }
                            let app_state = displayed_workspace.read(cx).app_state().clone();
                            let project = Project::local(
                                app_state.client.clone(),
                                app_state.managed_resources.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                None,
                                project::LocalProjectFlags::default(),
                                cx,
                            );
                            cx.new(|cx| Workspace::new(None, project, app_state, window, cx))
                        });

                    let snapshot = displayed_workspace.update(cx, |workspace, cx| {
                        workspace.serialize_detached_workspace(window, cx)
                    });
                    this.activate_internal(replacement, None, true, window, cx);
                    snapshots.extend(this.detach_workspace_internal(
                        &displayed_workspace,
                        Some(snapshot),
                        cx,
                    ));
                    removed_any = true;
                }

                if removed_any {
                    this.serialize(cx);
                    cx.notify();
                }

                let active_after_detach = reopen_key.as_ref().map(|_| active_selection(this));
                (removed_any, reopen_key, snapshots, active_after_detach)
            };
            let (removed_any, reopen_key, snapshots, active_after_detach) =
                cx.update(|window, cx| {
                    if !workspaces_unchanged(cx) {
                        return Ok((false, None, Vec::new(), None));
                    }
                    let Some(after_detach) = prepare_detach(cx) else {
                        return Ok((false, None, Vec::new(), None));
                    };
                    let (removed, mut reopen_key, snapshots, active) =
                        this.update(cx, |this, cx| detach(this, window, cx))?;
                    if removed && after_detach(window, cx) {
                        reopen_key = None;
                    }
                    anyhow::Ok((removed, reopen_key, snapshots, active))
                })??;

            futures::future::join_all(snapshots).await;
            if let (Some(key), Some(selection)) = (reopen_key, active_after_detach)
                && let Some((paths, app_state, window)) =
                    this.update_in(cx, |this, window, cx| {
                        if active_selection(this) != selection {
                            return None;
                        }
                        let paths = key.path_list().clone();
                        if let Some(workspace) = this.local_workspace_for_paths(&paths, cx) {
                            this.activate(workspace, None, window, cx);
                            return None;
                        }
                        Some((
                            paths,
                            this.workspace().read(cx).app_state().clone(),
                            window.window_handle().downcast::<MultiWorkspace>()?,
                        ))
                    })?
            {
                gpui::AsyncApp::update(cx, |cx| {
                    Workspace::activate_local_if(
                        paths.paths().to_vec(),
                        app_state,
                        window,
                        move |this, window, cx| {
                            if active_selection(this) != selection {
                                return false;
                            }
                            // The fallback may have been opened while we were loading it.
                            if let Some(workspace) = this.local_workspace_for_paths(&paths, cx) {
                                this.activate(workspace, None, window, cx);
                                return false;
                            }
                            true
                        },
                        cx,
                    )
                })
                .await?;
            }

            Ok(removed_any)
        })
    }

    pub fn open_project(
        &mut self,
        paths: Vec<PathBuf>,
        open_mode: OpenMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Workspace>>> {
        if self.multi_workspace_enabled(cx) {
            let project = self.workspace().read(cx).project().read(cx);
            let empty_workspace = if project.is_local()
                && project.visible_worktrees(cx).next().is_none()
            {
                Some(self.workspace().clone())
            } else {
                None
            };

            cx.spawn_in(window, async move |this, cx| {
                if let Some(empty_workspace) = empty_workspace.as_ref() {
                    let should_continue = empty_workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.prepare_to_close(CloseIntent::ReplaceWindow, window, cx)
                        })?
                        .await?;
                    if !should_continue {
                        return Ok(empty_workspace.clone());
                    }
                }

                let create_task = this.update_in(cx, |this, window, cx| {
                    this.find_or_create_local_workspace(
                        PathList::new(&paths),
                        None,
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })?;
                let new_workspace = create_task.await?;

                if let Some(empty_workspace) = empty_workspace
                    && empty_workspace != new_workspace
                {
                    this.update(cx, |this, cx| {
                        if this.is_workspace_retained(&empty_workspace) {
                            this.detach_workspace(&empty_workspace, cx);
                        }
                    })?;
                }

                Ok(new_workspace)
            })
        } else {
            let workspace = self.workspace().clone();
            let project = workspace.read(cx).project().read(cx);
            let reuse_workspace = open_mode != OpenMode::NewWindow
                && project.is_local()
                && project.visibility_for_paths(&paths, true, cx).is_some();
            cx.spawn_in(window, async move |_, cx| {
                if reuse_workspace {
                    let results = workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_paths(
                                paths,
                                OpenOptions {
                                    visible: Some(OpenVisible::All),
                                    ..OpenOptions::default()
                                },
                                None,
                                window,
                                cx,
                            )
                        })?
                        .await;
                    workspace.update(cx, |workspace, cx| {
                        for result in results.into_iter().flatten() {
                            if let Err(error) = result {
                                workspace.show_error(error, cx);
                            }
                        }
                    });
                    return Ok(workspace);
                }
                let should_continue = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.prepare_to_close(crate::CloseIntent::ReplaceWindow, window, cx)
                    })?
                    .await?;
                if should_continue {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            Workspace::new_local(
                                paths,
                                workspace.app_state().clone(),
                                window.window_handle().downcast(),
                                None,
                                None,
                                open_mode,
                                cx,
                            )
                        })?
                        .await
                        .map(|result| result.workspace)
                } else {
                    Ok(workspace)
                }
            })
        }
    }
}

impl Render for MultiWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let multi_workspace_enabled = self.multi_workspace_enabled(cx);
        let sidebar_side = self.sidebar_side(cx);
        let sidebar_on_right = sidebar_side == SidebarSide::Right;

        let sidebar: Option<AnyElement> = if multi_workspace_enabled
            && self.sidebar_open()
            && !threads_sidebar_in_agent_panel(cx)
        {
            self.sidebar.as_ref().map(|sidebar_handle| {
                let weak = cx.weak_entity();

                let sidebar_width = sidebar_handle.width(cx);
                let resize_handle = deferred(
                    div()
                        .id("sidebar-resize-handle")
                        .absolute()
                        .when(!sidebar_on_right, |el| {
                            el.right(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .when(sidebar_on_right, |el| {
                            el.left(-SIDEBAR_RESIZE_HANDLE_SIZE / 2.)
                        })
                        .top(px(0.))
                        .h_full()
                        .w(SIDEBAR_RESIZE_HANDLE_SIZE)
                        .cursor_col_resize()
                        .on_drag(DraggedSidebar, |dragged, _, _, cx| {
                            cx.stop_propagation();
                            cx.new(|_| dragged.clone())
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                            if event.click_count == 2 {
                                weak.update(cx, |this, cx| {
                                    if let Some(sidebar) = this.sidebar.as_mut() {
                                        sidebar.set_width(None, cx);
                                    }
                                    this.serialize(cx);
                                })
                                .ok();
                                cx.stop_propagation();
                            } else {
                                weak.update(cx, |this, cx| {
                                    this.serialize(cx);
                                })
                                .ok();
                            }
                        })
                        .occlude(),
                );

                div()
                    .id("sidebar-container")
                    .relative()
                    .h_full()
                    .w(sidebar_width)
                    .flex_shrink_0()
                    .child(sidebar_handle.to_any())
                    .child(resize_handle)
                    .into_any_element()
            })
        } else {
            None
        };

        let (left_sidebar, right_sidebar) = if sidebar_on_right {
            (None, sidebar)
        } else {
            (sidebar, None)
        };

        let ui_font = theme_settings::setup_ui_font(window, cx);
        let text_color = cx.theme().colors().text;

        let workspace = self.workspace().clone();
        let workspace_key_context = workspace.update(cx, |workspace, cx| workspace.key_context(cx));
        let root = workspace.update(cx, |workspace, cx| workspace.actions(h_flex(), window, cx));
        let (has_title_bar, has_status_bar) = {
            let workspace = workspace.read(cx);
            (
                workspace.titlebar_item().is_some(),
                workspace.status_bar_visible(cx),
            )
        };
        let rounded_corners = Corners {
            top_left: has_title_bar || left_sidebar.is_some(),
            top_right: has_title_bar || right_sidebar.is_some(),
            bottom_right: has_status_bar || right_sidebar.is_some(),
            bottom_left: has_status_bar || left_sidebar.is_some(),
        };

        client_side_decorations_with_rounded_corners(
            root.key_context(workspace_key_context)
                .relative()
                .size_full()
                .font(ui_font)
                .text_color(text_color)
                .on_action(cx.listener(Self::close_window))
                .when(self.multi_workspace_enabled(cx), |this| {
                    this.on_action(cx.listener(
                        |this: &mut Self, _: &ToggleWorkspaceSidebar, window, cx| {
                            this.toggle_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &CloseWorkspaceSidebar, window, cx| {
                            this.close_sidebar_action(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, _: &FocusWorkspaceSidebar, window, cx| {
                            this.focus_sidebar(window, cx);
                        },
                    ))
                    .on_action(cx.listener(
                        |this: &mut Self, action: &ToggleThreadSwitcher, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.toggle_thread_switcher(action.select_last, window, cx);
                            }
                        },
                    ))
                    .on_action(
                        cx.listener(|this: &mut Self, _: &ImportThreads, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.import_threads(window, cx);
                            }
                        }),
                    )
                    .on_action(cx.listener(|this: &mut Self, _: &NextProject, window, cx| {
                        if let Some(sidebar) = &this.sidebar {
                            sidebar.cycle_project(true, window, cx);
                        }
                    }))
                    .on_action(
                        cx.listener(|this: &mut Self, _: &PreviousProject, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.cycle_project(false, window, cx);
                            }
                        }),
                    )
                    .on_action(
                        cx.listener(|this: &mut Self, _: &MoveProjectUp, _window, cx| {
                            let key = this.project_group_key_for_workspace(this.workspace(), cx);
                            this.move_project_group_up(&key, cx);
                        }),
                    )
                    .on_action(
                        cx.listener(|this: &mut Self, _: &MoveProjectDown, _window, cx| {
                            let key = this.project_group_key_for_workspace(this.workspace(), cx);
                            this.move_project_group_down(&key, cx);
                        }),
                    )
                    .on_action(cx.listener(|this: &mut Self, _: &NextThread, window, cx| {
                        if let Some(sidebar) = &this.sidebar {
                            sidebar.cycle_thread(true, window, cx);
                        }
                    }))
                    .on_action(
                        cx.listener(|this: &mut Self, _: &PreviousThread, window, cx| {
                            if let Some(sidebar) = &this.sidebar {
                                sidebar.cycle_thread(false, window, cx);
                            }
                        }),
                    )
                    .when(self.project_group_keys().len() >= 2, |el| {
                        el.on_action(cx.listener(
                            |this: &mut Self, _: &MoveProjectToNewWindow, window, cx| {
                                let key =
                                    this.project_group_key_for_workspace(this.workspace(), cx);
                                this.open_project_group_in_new_window(&key, window, cx)
                                    .detach_and_log_err(cx);
                            },
                        ))
                    })
                })
                .when(
                    self.sidebar_open() && self.multi_workspace_enabled(cx),
                    |this| {
                        this.on_drag_move(cx.listener(
                            move |this: &mut Self,
                                  e: &DragMoveEvent<DraggedSidebar>,
                                  window,
                                  cx| {
                                if let Some(sidebar) = &this.sidebar {
                                    let new_width = if sidebar_on_right {
                                        window.bounds().size.width - e.event.position.x
                                    } else {
                                        e.event.position.x
                                    };
                                    sidebar.set_width(Some(new_width), cx);
                                }
                            },
                        ))
                    },
                )
                .children(left_sidebar)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .size_full()
                        .overflow_hidden()
                        .child(self.workspace().clone()),
                )
                .children(right_sidebar)
                .child(self.workspace().read(cx).modal_layer.clone())
                .children(self.sidebar_overlay.as_ref().map(|view| {
                    deferred(div().absolute().size_full().inset_0().occlude().child(
                        v_flex().h(px(0.0)).top_20().items_center().child(
                            h_flex().occlude().child(view.clone()).on_mouse_down(
                                MouseButton::Left,
                                |_, _, cx| {
                                    cx.stop_propagation();
                                },
                            ),
                        ),
                    ))
                    .with_priority(2)
                }))
                // Above the sidebar overlay, since a chord can be pending inside it too.
                .children(
                    self.pending_bindings_popup
                        .clone()
                        .map(|popup| deferred(popup).with_priority(3)),
                ),
            rounded_corners,
            window,
            cx,
        )
    }
}

#[cfg(test)]
mod rekey_tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::DisableAiSettings;
    use serde_json::json;

    fn init(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            DisableAiSettings::register(cx);
        });
    }

    #[gpui::test]
    async fn test_rekey_project_group_keeps_old_group_only_for_a_retained_workspace(
        cx: &mut TestAppContext,
    ) {
        init(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
        let project = Project::test(fs, ["/root_a".as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        multi_workspace.update(cx, |mw, cx| mw.open_sidebar(cx));
        cx.run_until_parked();
        let origin = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let old_key = origin.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
        let new_key = old_key.clone().with_redacted_route_slot(0);
        assert_ne!(old_key, new_key);
        assert!(old_key.matches_identity_and_engine(&new_key));

        multi_workspace.update(cx, |mw, cx| {
            mw.rekey_project_group(&old_key, &new_key, false, cx);
            assert!(mw.group_state_by_key(&old_key).is_some());
            assert!(mw.group_state_by_key(&new_key).is_some());
            let index = mw.held_index(&origin).unwrap();
            mw.held.remove(index);
            let final_key = old_key.clone().with_redacted_route_slot(1);
            mw.rekey_project_group(&old_key, &final_key, false, cx);
            assert!(mw.group_state_by_key(&old_key).is_none());
            assert!(mw.group_state_by_key(&final_key).is_some());
        });
    }
}
