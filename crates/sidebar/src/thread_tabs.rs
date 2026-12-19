use super::*;
use gpui::{Bounds, Point, ScrollHandle};
use std::ops::Range;
use ui::{IconButtonShape, Indicator, TabBar, TabCloseSide, TabPosition};
use workspace::TabBarSettings;
use workspace::item::{ClosePosition, ItemSettings, ShowCloseButton};

/// The unified session tab strip that stands in for the sidebar at the top of the agent panel.
/// It renders threads and terminals from every project group in `MultiWorkspace`, placing
/// window/panel controls on row 0 and letting rows 1..N span the full width of the panel.
pub(crate) struct ThreadTabsRow {
    sidebar: WeakEntity<Sidebar>,
    scroll_handle: ScrollHandle,
    scrolled_to: Option<(usize, usize)>,
    last_viewport_width: Option<Pixels>,
    tab_rows: ui::TabRows,
    slots_builder: Option<workspace::AgentPanelTabSlotsBuilder>,
    _observe_sidebar: gpui::Subscription,
    _observe_settings: gpui::Subscription,
}

/// Wrapped unified session tab rows fill 100% of each row with equal `1 / capacity` grid
/// columns (no trailing minimum filler gap; empty space on partial rows still drags the window).
const AGENT_PANEL_TAB_FILLER_WIDTH: Pixels = px(0.);

impl ThreadTabsRow {
    pub(crate) fn new(sidebar: &Entity<Sidebar>, cx: &mut Context<Self>) -> Self {
        Self {
            sidebar: sidebar.downgrade(),
            scroll_handle: ScrollHandle::new(),
            scrolled_to: None,
            last_viewport_width: None,
            tab_rows: ui::TabRows::default(),
            slots_builder: None,
            _observe_sidebar: cx.observe(sidebar, |_, _, cx| cx.notify()),
            _observe_settings: cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
        }
    }

    pub(crate) fn set_slots_builder(&mut self, slots: workspace::AgentPanelTabSlotsBuilder) {
        self.slots_builder = Some(slots);
    }

    pub(crate) fn render_with_slots(
        &mut self,
        row: RenderedTabsRow,
        row_ranges: Vec<Range<usize>>,
        start_slot: Option<AnyElement>,
        end_slot: Vec<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let make_filler = |id: ElementId, min_width: Pixels, window: &mut Window, cx: &mut App| {
            let filler = div()
                .id(id)
                .min_w(min_width)
                .h(Tab::container_height(cx))
                .flex_grow_1()
                .child("");
            if workspace::title_bar_in_status_bar(cx) {
                workspace::move_window_on_drag(filler, window, cx)
            } else {
                filler
            }
        };

        let max_tab_rows = TabBarSettings::get_global(cx).max_tab_rows.max(1);
        let tab_settings = TabSettings::get(cx);
        let can_wrap =
            max_tab_rows > 1 && tab_settings.min_width.is_some() && tab_settings.max_width.is_some();
        let filler_width = if can_wrap {
            AGENT_PANEL_TAB_FILLER_WIDTH
        } else {
            ui::TAB_BAR_FILLER_MIN_WIDTH.to_pixels(window.rem_size())
        };

        let last_row_start = row_ranges.last().map_or(0, |range| range.start);
        let scroll_target = row.active_index.map(|index| (index, last_row_start));
        if scroll_target != self.scrolled_to {
            self.scroll_handle.set_offset(Point::default());
            if let Some((index, start)) = scroll_target
                && index >= start
            {
                self.scroll_handle.scroll_to_item(index - start);
            }
            if self.scroll_handle.bounds().size.width > px(0.) {
                self.scrolled_to = scroll_target;
            }
        }

        let entity = cx.weak_entity();
        let capacity_widths = tab_settings
            .min_width
            .map(|min_width| (min_width, filler_width));
        let measure_full_width = {
            let entity = entity.clone();
            move |children_bounds: Vec<Bounds<Pixels>>, _: &mut Window, cx: &mut App| {
                let (Some(bounds), Some(row)) = (children_bounds.first(), entity.upgrade()) else {
                    return;
                };
                row.update(cx, |this, cx| {
                    if this
                        .tab_rows
                        .update_widths(None, Some(bounds.size.width), capacity_widths)
                    {
                        let row = cx.weak_entity();
                        cx.defer(move |cx| {
                            row.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                });
            }
        };
        let measure_row = move |first_row: bool, last_row: bool| {
            let entity = entity.clone();
            move |children_bounds: Vec<Bounds<Pixels>>, _: &mut Window, cx: &mut App| {
                let (Some(bounds), Some(row)) = (children_bounds.first(), entity.upgrade()) else {
                    return;
                };
                row.update(cx, |this, cx| {
                    let first_w = bounds.size.width;
                    let widths_changed = first_row
                        && this
                            .tab_rows
                            .update_widths(Some(first_w), None, capacity_widths);
                    let mut scroll_queued = false;
                    if last_row {
                        let viewport_width = this.scroll_handle.bounds().size.width;
                        let previous_width = this.last_viewport_width.replace(viewport_width);
                        // Retry after the viewport is measured, even when the row
                        // partition is unchanged. Keep user scrolling at a stable width.
                        if viewport_width > px(0.)
                            && previous_width != Some(viewport_width)
                            && this.scroll_handle.max_offset().x > px(0.)
                            && let Some((index, start)) = scroll_target
                            && let Some(local_ix) = index.checked_sub(start)
                        {
                            this.scroll_handle.scroll_to_item(local_ix);
                            scroll_queued = true;
                        }
                    }
                    if widths_changed || scroll_queued {
                        // Prepaint invalidation cannot schedule another frame.
                        let row = cx.weak_entity();
                        cx.defer(move |cx| {
                            row.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                });
            }
        };

        if !can_wrap {
            let filler = make_filler("tab_bar_filler".into(), filler_width, window, cx);
            let bar = TabBar::new("agent-panel-threads-tab-bar")
                .when_some(start_slot, |this, slot| this.start_child(slot))
                .end_children(end_slot)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_x_hidden()
                        .on_children_prepainted(measure_row(true, true))
                        .child(
                            h_flex()
                                .id("agent_panel_thread_tabs")
                                .overflow_x_scroll()
                                .w_full()
                                .min_w_0()
                                .track_scroll(&self.scroll_handle)
                                .children(row.tabs)
                                .child(filler),
                        ),
                );
            return div()
                .w_full()
                .min_w_0()
                .flex_none()
                .on_children_prepainted(measure_full_width)
                .child(bar)
                .into_any_element();
        }

        let mut remaining_tabs = row.tabs.into_iter();
        let row_count = row_ranges.len();
        let mut start_slot = start_slot;
        let mut end_slot = Some(end_slot);
        let mut rows_container = v_flex()
            .id("agent-panel-threads-tab-rows")
            .w_full()
            .flex_none();

        for (row_ix, range) in row_ranges.into_iter().enumerate() {
            let row_tabs: Vec<AnyElement> = remaining_tabs.by_ref().take(range.len()).collect();
            let is_last_row = row_ix + 1 == row_count;
            let tab_bar_id: ElementId = if row_ix == 0 {
                "agent-panel-threads-tab-bar".into()
            } else {
                ("agent-panel-threads-tab-bar", row_ix).into()
            };
            let row_id: ElementId = if row_ix == 0 {
                "agent_panel_thread_tabs".into()
            } else {
                ("agent_panel_thread_tabs", row_ix).into()
            };
            let filler_id: ElementId = if row_ix == 0 {
                "tab_bar_filler".into()
            } else {
                ("tab_bar_filler", row_ix).into()
            };
            let filler = make_filler(filler_id, filler_width, window, cx);

            let inner_row = h_flex()
                .id(row_id)
                .w_full()
                .min_w_0()
                .h(Tab::container_height(cx))
                .map(|this| {
                    if is_last_row {
                        this.overflow_x_scroll().track_scroll(&self.scroll_handle)
                    } else {
                        this.overflow_x_hidden()
                    }
                })
                .children(row_tabs)
                .child(filler);

            let row_wrapper = div()
                .w_full()
                .min_w_0()
                .overflow_x_hidden()
                .when(row_ix == 0 || is_last_row, |this| {
                    this.on_children_prepainted(measure_row(row_ix == 0, is_last_row))
                })
                .child(inner_row);

            let mut tab_bar = TabBar::new(tab_bar_id).child(row_wrapper);
            if row_ix == 0 {
                if let Some(slot) = start_slot.take() {
                    tab_bar = tab_bar.start_child(slot);
                }
                if let Some(slots) = end_slot.take() {
                    tab_bar = tab_bar.end_children(slots);
                }
            }
            rows_container = rows_container.child(tab_bar);
        }

        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .on_children_prepainted(measure_full_width)
            .child(rows_container)
            .into_any_element()
    }
}

impl Render for ThreadTabsRow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(sidebar) = self.sidebar.upgrade() else {
            return div().into_any_element();
        };
        let (start_slot, end_slot) = self
            .slots_builder
            .as_ref()
            .map(|build| build(window, cx))
            .unwrap_or((None, Vec::new()));
        let tab_rows = self.tab_rows;
        let (row, row_ranges) =
            sidebar.update(cx, |sidebar, cx| sidebar.render_thread_tabs(tab_rows, window, cx));
        self.render_with_slots(row, row_ranges, start_slot, end_slot, window, cx)
    }
}

pub(crate) struct RenderedTabsRow {
    tabs: Vec<AnyElement>,
    active_index: Option<usize>,
}

pub(crate) struct SessionTabEntry {
    pub(crate) entry_ix: usize,
    pub(crate) entry: ListEntry,
    pub(crate) group_key: ProjectGroupKey,
    pub(crate) group_label: SharedString,
}

fn tab_position(index: usize, count: usize, active_index: Option<usize>) -> TabPosition {
    if index == 0 {
        TabPosition::First
    } else if index + 1 == count {
        TabPosition::Last
    } else {
        TabPosition::Middle(active_index.map_or(Ordering::Equal, |active| index.cmp(&active)))
    }
}

/// The `tabs.*` settings the editor's tabs follow, copied so that rendering can keep using
/// `cx` mutably.
#[derive(Clone, Copy)]
struct TabSettings {
    close_side: TabCloseSide,
    show_close_button: ShowCloseButton,
    min_width: Option<Pixels>,
    max_width: Option<Pixels>,
}

impl TabSettings {
    fn get(cx: &App) -> Self {
        let settings = ItemSettings::get_global(cx);
        Self {
            close_side: match settings.close_position {
                ClosePosition::Left => TabCloseSide::Start,
                ClosePosition::Right => TabCloseSide::End,
            },
            show_close_button: settings.show_close_button,
            min_width: settings.min_width,
            max_width: settings.max_width,
        }
    }
}

fn tab_label(title: SharedString, is_active: bool, settings: TabSettings) -> AnyElement {
    let truncate_middle = settings.max_width.is_some();
    div()
        .when(truncate_middle, |this| this.flex_1().min_w_0())
        .child(
            Label::new(title)
                .single_line()
                .color(if is_active {
                    Color::Default
                } else {
                    Color::Muted
                })
                .when(truncate_middle, |this| this.truncate_middle()),
        )
        .into_any_element()
}

/// Wraps a tab's icon and label the way the editor's tabs do, including the width bounds.
fn tab_content(
    id: impl Into<ElementId>,
    tooltip: SharedString,
    children: Vec<AnyElement>,
    settings: TabSettings,
) -> impl IntoElement {
    h_flex()
        .id(id)
        .gap_1()
        .when(
            settings.min_width.is_some() || settings.max_width.is_some(),
            |this| this.flex_grow(1.),
        )
        .when(settings.max_width.is_some(), |this| {
            this.min_w_0().overflow_hidden()
        })
        .children(children)
        .tooltip(Tooltip::text(tooltip))
}

/// The close button of a closable tab, shown as `tabs.show_close_button` asks.
fn close_button(
    id: impl Into<ElementId>,
    icon: IconName,
    tooltip: &'static str,
    settings: TabSettings,
) -> Option<IconButton> {
    let button = match settings.show_close_button {
        ShowCloseButton::Always => IconButton::new(id, icon),
        ShowCloseButton::Hover => IconButton::new(id, icon).visible_on_hover(""),
        ShowCloseButton::Hidden => return None,
    };
    Some(
        button
            .shape(IconButtonShape::Square)
            .icon_color(Color::Muted)
            .size(ButtonSize::None)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text(tooltip)),
    )
}

enum CloseTab {
    StopThread(ThreadId),
    RemoveDraft(ThreadId, ThreadEntryWorkspace),
    ArchiveThread(acp::SessionId),
    CloseTerminal(TerminalThreadMetadata, ThreadEntryWorkspace),
}

pub(crate) fn format_group_location(group_key: &ProjectGroupKey) -> String {
    let paths = group_key
        .path_list()
        .paths()
        .iter()
        .map(|path| path.display().to_string())
        .join(", ");
    match group_key.host() {
        Some(host) if !paths.is_empty() => format!("{}:{paths}", host.display_name()),
        Some(host) => host.display_name(),
        None => paths,
    }
}

fn is_bare_shell_name(name: &str) -> bool {
    let stripped = name.trim_start_matches('-');
    let base = stripped
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(stripped)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "bash" | "zsh" | "fish" | "nu" | "pwsh" | "cmd" | "cmd.exe" | "powershell"
            | "powershell.exe" | "dash" | "ksh" | "tcsh" | "csh" | "ash" | "busybox"
    )
}

pub(crate) fn is_default_terminal_title(metadata: &TerminalThreadMetadata) -> bool {
    if metadata
        .custom_title
        .as_ref()
        .is_some_and(|title| !title.trim().is_empty())
    {
        return false;
    }
    let raw_title = metadata.title.as_ref();
    let title = terminal_title_prefix(raw_title)
        .map(|prefix| &raw_title[prefix.len()..])
        .unwrap_or(raw_title)
        .trim();
    title.is_empty()
        || title.eq_ignore_ascii_case("Terminal")
        || title.eq_ignore_ascii_case("Agent Terminal")
        || is_bare_shell_name(title)
}

fn session_tooltip(chip_title: &SharedString, group_label: &SharedString, display_title: &SharedString, group_key: &ProjectGroupKey) -> SharedString {
    let location = format_group_location(group_key);
    if location.is_empty() {
        return display_title.clone();
    }
    if chip_title == group_label && display_title == group_label {
        location.into()
    } else if display_title.trim().is_empty() {
        location.into()
    } else {
        format!("{display_title} — {location}").into()
    }
}

impl Sidebar {
    pub(crate) fn ordered_session_tab_entries(&self) -> Vec<SessionTabEntry> {
        let entries = &self.contents.entries;
        let mut result = Vec::new();
        let mut current_group: Option<(ProjectGroupKey, SharedString)> = None;
        let mut section: Vec<(usize, ListEntry)> = Vec::new();

        let flush_section = |section: &mut Vec<(usize, ListEntry)>,
                             current_group: &Option<(ProjectGroupKey, SharedString)>,
                             result: &mut Vec<SessionTabEntry>| {
            let Some((group_key, group_label)) = current_group.as_ref() else {
                section.clear();
                return;
            };
            // Keep creation order within each project group so tabs stay put during activity.
            section.sort_by_key(|(_, entry)| {
                let is_empty_draft = matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.draft == Some(DraftKind::Empty)
                );
                let created_at = match entry {
                    ListEntry::Thread(thread) => thread
                        .metadata
                        .created_at
                        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
                    ListEntry::Terminal(terminal) => terminal.metadata.created_at,
                    ListEntry::ProjectHeader { .. } => DateTime::<Utc>::MAX_UTC,
                };
                let id_key = match entry {
                    ListEntry::Thread(thread) => thread.metadata.thread_id.to_key_string(),
                    ListEntry::Terminal(terminal) => terminal.metadata.terminal_id.to_string(),
                    ListEntry::ProjectHeader { .. } => String::new(),
                };
                (is_empty_draft, created_at, id_key)
            });
            for (entry_ix, entry) in section.drain(..) {
                result.push(SessionTabEntry {
                    entry_ix,
                    entry,
                    group_key: group_key.clone(),
                    group_label: group_label.clone(),
                });
            }
        };

        for (entry_ix, entry) in entries.iter().enumerate() {
            match entry {
                ListEntry::ProjectHeader { key, label, .. } => {
                    flush_section(&mut section, &current_group, &mut result);
                    current_group = Some((key.clone(), label.clone()));
                }
                ListEntry::Thread(_) | ListEntry::Terminal(_) => {
                    section.push((entry_ix, entry.clone()));
                }
            }
        }
        flush_section(&mut section, &current_group, &mut result);
        result
    }

    #[cfg(test)]
    pub(crate) fn ordered_thread_tab_entries(&self) -> Vec<(usize, ListEntry)> {
        self.ordered_session_tab_entries()
            .into_iter()
            .map(|item| (item.entry_ix, item.entry))
            .collect()
    }

    pub(crate) fn render_thread_tabs(
        &mut self,
        tab_rows: ui::TabRows,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (RenderedTabsRow, Vec<Range<usize>>) {
        let tab_bar_settings = TabBarSettings::get_global(cx);
        let chip = tab_bar_settings.unpinned_tab_chips;
        let max_tab_rows = tab_bar_settings.max_tab_rows.max(1);
        let settings = TabSettings::get(cx);
        let wrap_widths = settings.min_width.zip(settings.max_width);
        let can_wrap = max_tab_rows > 1 && wrap_widths.is_some();
        let rows = self.ordered_session_tab_entries();
        let active_workspace = self.active_workspace(cx);

        let count = rows.len();
        let row_ranges = if can_wrap {
            tab_rows.ranges(
                count,
                settings.min_width,
                AGENT_PANEL_TAB_FILLER_WIDTH,
                max_tab_rows,
            )
        } else {
            vec![0..count]
        };
        let active_index = rows.iter().position(|item| {
            self.active_entry.as_ref().is_some_and(|active| {
                active.matches_entry(&item.entry)
                    && active_workspace.as_ref() == Some(active.workspace())
            })
        });
        let tabs = rows
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let (row_ix, row_range) = row_ranges
                    .iter()
                    .enumerate()
                    .find(|(_, range)| range.contains(&index))
                    .map(|(row_ix, range)| (row_ix, range.clone()))
                    .unwrap_or((0, 0..count));
                let position = tab_position(
                    index - row_range.start,
                    row_range.len(),
                    active_index
                        .filter(|active| row_range.contains(active))
                        .map(|active| active - row_range.start),
                );
                let is_active = active_index == Some(index);
                let row_width = if row_ix == 0 {
                    tab_rows.first_row_width
                } else {
                    tab_rows.full_row_width.or(tab_rows.first_row_width)
                };
                let col_w = wrap_widths.filter(|_| can_wrap).and_then(|(min_w, _)| {
                    ui::TabRows::column_width(row_width, min_w, AGENT_PANEL_TAB_FILLER_WIDTH)
                });
                let use_grid_column = col_w.is_some();
                let tab = match item.entry {
                    ListEntry::Thread(thread) => Some(self.render_thread_tab(
                        index,
                        item.entry_ix,
                        &thread,
                        &item.group_key,
                        &item.group_label,
                        position,
                        is_active,
                        chip,
                        use_grid_column,
                        cx,
                    )),
                    ListEntry::Terminal(terminal) => Some(self.render_terminal_tab(
                        index,
                        item.entry_ix,
                        &terminal,
                        &item.group_key,
                        &item.group_label,
                        position,
                        is_active,
                        chip,
                        use_grid_column,
                        cx,
                    )),
                    ListEntry::ProjectHeader { .. } => None,
                }?;
                Some(if let Some((min_w, max_w)) = wrap_widths.filter(|_| can_wrap) {
                    ui::TabRows::wrap_grid_tab(tab, min_w, max_w, col_w).into_any_element()
                } else {
                    tab
                })
            })
            .collect();

        (RenderedTabsRow { tabs, active_index }, row_ranges)
    }

    fn close_tab(&mut self, close: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        match close {
            CloseTab::StopThread(thread_id) => self.stop_thread(thread_id, cx),
            CloseTab::RemoveDraft(thread_id, workspace) => {
                self.remove_draft(*thread_id, workspace, window, cx)
            }
            CloseTab::ArchiveThread(session_id) => self.archive_thread(session_id, window, cx),
            CloseTab::CloseTerminal(metadata, workspace) => {
                self.close_terminal(metadata, workspace, window, cx)
            }
        }
    }

    /// Leaves the history the agent panel shows in place of the thread.
    fn leave_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.view, SidebarView::Archive(_)) {
            self.show_thread_list(window, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_thread_tab(
        &mut self,
        index: usize,
        entry_ix: usize,
        thread: &Arc<ThreadEntry>,
        group_key: &ProjectGroupKey,
        group_label: &SharedString,
        position: TabPosition,
        is_active: bool,
        chip: bool,
        use_grid_column: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let settings = TabSettings::get(cx);
        let thread_id = thread.metadata.thread_id;
        let display_title = thread.metadata.display_title();
        let uses_default_title = thread.draft == Some(DraftKind::Empty)
            || display_title.trim().is_empty()
            || display_title == DEFAULT_THREAD_TITLE;
        let chip_title = if uses_default_title {
            group_label.clone()
        } else {
            display_title.clone()
        };
        let tooltip = session_tooltip(&chip_title, group_label, &display_title, group_key);
        let is_running = matches!(
            thread.status,
            AgentThreadStatus::Running
                | AgentThreadStatus::WaitingForConfirmation
                | AgentThreadStatus::Unconfirmed
        );

        let indicator = match thread.status {
            AgentThreadStatus::Running => Some(
                Icon::new(IconName::LoadCircle)
                    .size(IconSize::XSmall)
                    .color(Color::Muted)
                    .with_rotate_animation(2)
                    .into_any_element(),
            ),
            AgentThreadStatus::WaitingForConfirmation => Some(
                Icon::new(IconName::Warning)
                    .size(IconSize::XSmall)
                    .color(Color::Warning)
                    .into_any_element(),
            ),
            AgentThreadStatus::Unconfirmed => Some(
                Icon::new(IconName::Info)
                    .size(IconSize::XSmall)
                    .color(Color::Muted)
                    .into_any_element(),
            ),
            AgentThreadStatus::Error => {
                Some(Indicator::dot().color(Color::Error).into_any_element())
            }
            AgentThreadStatus::Completed if self.contents.is_thread_notified(&thread_id) => {
                Some(Indicator::dot().color(Color::Accent).into_any_element())
            }
            AgentThreadStatus::Completed => None,
        };

        let icon = if thread.draft.is_some() {
            Icon::new(IconName::Circle)
                .size(IconSize::Small)
                .color(Color::Custom(cx.theme().colors().icon_muted.opacity(0.2)))
        } else if let Some(svg) = thread.icon_from_external_svg.clone() {
            Icon::from_external_svg(svg)
                .size(IconSize::Small)
                .color(Color::Muted)
        } else {
            Icon::new(thread.icon)
                .size(IconSize::Small)
                .color(Color::Muted)
        };

        let is_renaming = self.rename_target == Some(RenameTarget::Thread(thread_id));
        let label = if is_renaming {
            self.render_rename_title_editor(cx)
        } else {
            tab_label(chip_title, is_active, settings)
        };

        let close = if is_running {
            Some((
                CloseTab::StopThread(thread_id),
                IconName::Stop,
                "Stop Generation",
            ))
        } else {
            match (&thread.draft, thread.metadata.session_id.clone()) {
                (Some(_), _) => Some((
                    CloseTab::RemoveDraft(thread_id, thread.workspace.clone()),
                    IconName::Close,
                    "Discard Draft",
                )),
                (None, Some(session_id)) => Some((
                    CloseTab::ArchiveThread(session_id),
                    IconName::Close,
                    "Archive Thread",
                )),
                (None, None) => None,
            }
        };
        let close = close.map(Rc::new);
        let close_button = close.as_ref().and_then(|close| {
            let (_, icon, tooltip) = close.as_ref();
            close_button(("close-thread-tab", index), *icon, tooltip, settings).map(|button| {
                let close = close.clone();
                button.on_click(cx.listener(move |this, _, window, cx| {
                    this.close_tab(&close.0, window, cx);
                }))
            })
        });

        let metadata = thread.metadata.clone();
        let thread_workspace = thread.workspace.clone();
        let tab = Tab::new(("thread-tab", index))
            .position(position)
            .close_side(settings.close_side)
            .toggle_state(is_active)
            .chip(chip)
            .map(|tab| {
                if use_grid_column {
                    tab.full_width()
                } else {
                    tab.min_width(settings.min_width)
                        .max_width(settings.max_width)
                }
            })
            .on_click(cx.listener({
                let title = display_title.clone();
                move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() > 1 {
                        this.start_renaming_entry(
                            entry_ix,
                            RenameTarget::Thread(thread_id),
                            title.clone(),
                            window,
                            cx,
                        );
                        return;
                    }
                    this.leave_history(window, cx);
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
                }
            }))
            .on_aux_click(cx.listener({
                let close = close.clone();
                move |this, event: &ClickEvent, window, cx| {
                    if !event.is_middle_click() {
                        return;
                    }
                    if let Some(close) = &close
                        && !matches!(close.0, CloseTab::StopThread(_))
                    {
                        this.close_tab(&close.0, window, cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .start_slot::<AnyElement>(indicator)
            .end_slot::<IconButton>(close_button)
            .child(tab_content(
                ("thread-tab-content", index),
                tooltip,
                vec![icon.into_any_element(), label],
                settings,
            ));

        match self.thread_context_menu(entry_ix, thread, Some(group_key.clone()), cx) {
            Some(menu) => right_click_menu(("thread-tab-menu", index))
                .trigger(move |_, _, _| tab)
                .menu(menu)
                .into_any_element(),
            None => right_click_menu(("thread-tab-menu", index))
                .trigger(move |_, _, _| tab)
                .menu(self.group_context_menu_for_tab(group_key.clone()))
                .into_any_element(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_terminal_tab(
        &mut self,
        index: usize,
        entry_ix: usize,
        terminal: &TerminalEntry,
        group_key: &ProjectGroupKey,
        group_label: &SharedString,
        position: TabPosition,
        is_active: bool,
        chip: bool,
        use_grid_column: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let settings = TabSettings::get(cx);
        let terminal_id = terminal.metadata.terminal_id;
        let display_title = terminal.metadata.display_title();
        let (icon, raw_title) = match split_leading_icon_char(&display_title, &[]) {
            Some((icon_char, title, _)) => (
                Label::new(icon_char)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
                title,
            ),
            None => (
                Icon::new(IconName::Terminal)
                    .size(IconSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
                display_title.clone(),
            ),
        };
        let chip_title = if is_default_terminal_title(&terminal.metadata) {
            group_label.clone()
        } else {
            raw_title
        };
        let tooltip = session_tooltip(&chip_title, group_label, &display_title, group_key);

        let is_renaming = self.rename_target == Some(RenameTarget::Terminal(terminal_id));
        let label = if is_renaming {
            self.render_rename_title_editor(cx)
        } else {
            tab_label(chip_title, is_active, settings)
        };
        let indicator = terminal
            .has_notification
            .then(|| Indicator::dot().color(Color::Accent));

        let close = Rc::new(CloseTab::CloseTerminal(
            terminal.metadata.clone(),
            terminal.workspace.clone(),
        ));
        let close_button = close_button(
            ("close-terminal-tab", index),
            IconName::Close,
            "Close Terminal",
            settings,
        )
        .map(|button| {
            let close = close.clone();
            button.on_click(cx.listener(move |this, _, window, cx| {
                this.close_tab(&close, window, cx);
            }))
        });

        let metadata = terminal.metadata.clone();
        let terminal_workspace = terminal.workspace.clone();
        let rename_title = terminal.metadata.editable_title();
        let tab = Tab::new(("terminal-tab", index))
            .position(position)
            .close_side(settings.close_side)
            .toggle_state(is_active)
            .chip(chip)
            .map(|tab| {
                if use_grid_column {
                    tab.full_width()
                } else {
                    tab.min_width(settings.min_width)
                        .max_width(settings.max_width)
                }
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() > 1 {
                    this.start_renaming_entry(
                        entry_ix,
                        RenameTarget::Terminal(terminal_id),
                        rename_title.clone(),
                        window,
                        cx,
                    );
                    return;
                }
                this.leave_history(window, cx);
                this.selection = None;
                this.activate_terminal_entry(
                    metadata.clone(),
                    terminal_workspace.clone(),
                    false,
                    window,
                    cx,
                );
            }))
            .on_aux_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if !event.is_middle_click() {
                    return;
                }
                this.close_tab(&close, window, cx);
                cx.stop_propagation();
            }))
            .start_slot::<Indicator>(indicator)
            .end_slot::<IconButton>(close_button)
            .child(tab_content(
                ("terminal-tab-content", index),
                tooltip,
                vec![icon, label],
                settings,
            ));

        right_click_menu(("terminal-tab-menu", index))
            .trigger(move |_, _, _| tab)
            .menu(self.terminal_context_menu(
                entry_ix,
                terminal,
                Some(group_key.clone()),
                cx,
            ))
            .into_any_element()
    }
}
