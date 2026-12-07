//! Zedr's collapsible, named tab groups.
//!
//! A group is a contiguous run of unpinned tabs in one pane. Groups are restored from a small
//! Zedr-owned database, because Zedr shares stock Zed's workspace database and must leave its
//! schema untouched.

use std::{
    cmp::Ordering,
    future::Future,
    mem,
    ops::Range,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering},
    },
};

use anyhow::Result;
use collections::{HashMap, HashSet};
use db::{
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Context, ElementId, Entity, EntityId,
    Global, Hsla, SharedString, Subscription, WeakEntity, Window, px,
};
use ui::{Chip, ContextMenu, Tab, TabPosition, prelude::*, right_click_menu};
use ui_input::{ERASED_EDITOR_FACTORY, ErasedEditor, ErasedEditorEvent};
use util::ResultExt as _;

use super::{Event, Pane, SaveIntent};
use crate::{
    ItemHandle, WorkspaceDb, WorkspaceId,
    persistence::model::{ItemId, SerializedItem},
};

/// Identifies a tab group across every pane for the lifetime of the app.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TabGroupId(u64);

impl TabGroupId {
    fn next() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self(NEXT_ID.fetch_add(1, AtomicOrdering::Relaxed))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabGroup {
    pub id: TabGroupId,
    pub name: SharedString,
    pub collapsed: bool,
}

impl TabGroup {
    pub fn label(&self) -> SharedString {
        if self.name.is_empty() {
            "Group".into()
        } else {
            self.name.clone()
        }
    }
}

#[derive(Default)]
pub(super) struct TabGroups {
    groups: Vec<TabGroup>,
    membership: HashMap<EntityId, TabGroupId>,
    /// Tabs picked with shift-click, anchored at the active tab.
    selection: Vec<EntityId>,
    rename: Option<TabGroupRename>,
}

struct TabGroupRename {
    group_id: TabGroupId,
    editor: Arc<dyn ErasedEditor>,
    _subscription: Subscription,
}

impl TabGroups {
    fn group(&self, group_id: TabGroupId) -> Option<&TabGroup> {
        self.groups.iter().find(|group| group.id == group_id)
    }

    fn group_mut(&mut self, group_id: TabGroupId) -> Option<&mut TabGroup> {
        self.groups.iter_mut().find(|group| group.id == group_id)
    }

    fn remove_empty_groups(&mut self) {
        let membership = &self.membership;
        self.groups
            .retain(|group| membership.values().any(|group_id| *group_id == group.id));
        if self
            .rename
            .as_ref()
            .is_some_and(|rename| self.group(rename.group_id).is_none())
        {
            self.rename = None;
        }
    }
}

pub(super) struct TabGroupMenu {
    item_ids: Vec<EntityId>,
    grouped_item_id: Option<EntityId>,
}

impl TabGroupMenu {
    pub(super) fn add_entries(
        self,
        menu: ContextMenu,
        pane: &Entity<Pane>,
        window: &Window,
    ) -> ContextMenu {
        let label = if self.item_ids.len() > 1 {
            "Add Tabs to New Group"
        } else {
            "Add Tab to New Group"
        };
        let item_ids = self.item_ids;
        menu.entry(
            label,
            None,
            window.handler_for(pane, move |pane, window, cx| {
                pane.add_tabs_to_new_group(&item_ids, window, cx);
            }),
        )
        .when_some(self.grouped_item_id, |menu, item_id| {
            menu.entry(
                "Remove from Group",
                None,
                window.handler_for(pane, move |pane, _, cx| {
                    pane.remove_tab_from_group(item_id, cx);
                }),
            )
        })
    }
}

impl Pane {
    pub fn tab_group_for_item(&self, item_id: EntityId) -> Option<&TabGroup> {
        self.tab_groups
            .group(*self.tab_groups.membership.get(&item_id)?)
    }

    fn tab_group_at(&self, index: usize) -> Option<&TabGroup> {
        if self.is_tab_pinned(index) {
            return None;
        }
        self.tab_group_for_item(self.items.get(index)?.item_id())
    }

    /// Tabs in a collapsed group are hidden, except the active tab, which always stays visible.
    pub(super) fn is_tab_hidden(&self, index: usize) -> bool {
        index != self.active_item_index && self.tab_group_at(index).is_some_and(|g| g.collapsed)
    }

    /// The group whose label is drawn right before the tab at `index`.
    fn tab_group_starting_at(&self, index: usize) -> Option<&TabGroup> {
        let group = self.tab_group_at(index)?;
        let previous_group_id = index
            .checked_sub(1)
            .and_then(|index| self.tab_group_at(index))
            .map(|group| group.id);
        (previous_group_id != Some(group.id)).then_some(group)
    }

    fn tab_group_range(&self, group_id: TabGroupId) -> Option<Range<usize>> {
        let in_group = |item: &dyn ItemHandle| {
            self.tab_groups.membership.get(&item.item_id()) == Some(&group_id)
        };
        let start = self.items.iter().position(|item| in_group(item.as_ref()))?;
        let len = self.items[start..]
            .iter()
            .take_while(|item| in_group(item.as_ref()))
            .count();
        Some(start..start + len)
    }

    pub(super) fn is_tab_selected(&self, item_id: EntityId) -> bool {
        self.tab_groups.selection.contains(&item_id)
    }

    /// Selects every visible, unpinned tab from the active tab through the tab at `index`.
    pub(super) fn select_tabs_through(&mut self, index: usize, cx: &mut Context<Self>) {
        let range = if index < self.active_item_index {
            index..=self.active_item_index
        } else {
            self.active_item_index..=index
        };
        self.tab_groups.selection = range
            .filter(|index| !self.is_tab_pinned(*index) && !self.is_tab_hidden(*index))
            .filter_map(|index| Some(self.items.get(index)?.item_id()))
            .collect();
        cx.notify();
    }

    pub(super) fn clear_tab_selection(&mut self, cx: &mut Context<Self>) {
        if !self.tab_groups.selection.is_empty() {
            self.tab_groups.selection.clear();
            cx.notify();
        }
    }

    pub(super) fn tab_group_menu(&self, item_id: EntityId) -> Option<TabGroupMenu> {
        let index = self.index_for_item_id(item_id)?;
        if self.is_tab_pinned(index) {
            return None;
        }
        let item_ids = if self.tab_groups.selection.len() > 1 && self.is_tab_selected(item_id) {
            self.tab_groups.selection.clone()
        } else {
            vec![item_id]
        };
        Some(TabGroupMenu {
            item_ids,
            grouped_item_id: self.tab_group_at(index).map(|_| item_id),
        })
    }

    /// Moves the given unpinned tabs out of their groups into a new group and starts editing
    /// its name.
    pub fn add_tabs_to_new_group(
        &mut self,
        item_ids: &[EntityId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<TabGroupId> {
        let item_ids = self
            .items
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                !self.is_tab_pinned(*index) && item_ids.contains(&item.item_id())
            })
            .map(|(_, item)| item.item_id())
            .collect::<Vec<_>>();
        if item_ids.is_empty() {
            return None;
        }

        let group_id = TabGroupId::next();
        self.tab_groups.groups.push(TabGroup {
            id: group_id,
            name: SharedString::default(),
            collapsed: false,
        });
        for item_id in item_ids {
            self.tab_groups.membership.insert(item_id, group_id);
        }
        self.tab_groups.selection.clear();
        self.tab_groups.remove_empty_groups();
        self.make_tab_groups_contiguous();
        self.start_tab_group_rename(group_id, window, cx);
        cx.emit(Event::TabGroupsChanged);
        cx.notify();
        Some(group_id)
    }

    pub fn remove_tab_from_group(&mut self, item_id: EntityId, cx: &mut Context<Self>) {
        if self.tab_groups.membership.remove(&item_id).is_some() {
            self.tab_groups.remove_empty_groups();
            // A tab removed from the middle of its group moves to the right of the group.
            self.make_tab_groups_contiguous();
            cx.emit(Event::TabGroupsChanged);
            cx.notify();
        }
    }

    pub fn ungroup_tabs(&mut self, group_id: TabGroupId, cx: &mut Context<Self>) {
        self.tab_groups
            .membership
            .retain(|_, member_group_id| *member_group_id != group_id);
        self.tab_groups.remove_empty_groups();
        cx.emit(Event::TabGroupsChanged);
        cx.notify();
    }

    fn close_tab_group(
        &mut self,
        group_id: TabGroupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let item_ids = self
            .tab_groups
            .membership
            .iter()
            .filter(|(_, member_group_id)| **member_group_id == group_id)
            .map(|(item_id, _)| *item_id)
            .collect::<HashSet<_>>();
        self.close_items(window, cx, SaveIntent::Close, &move |item_id| {
            item_ids.contains(&item_id)
        })
        .detach_and_log_err(cx);
    }

    /// Collapses or expands a group. Collapsing the active tab's group activates the nearest
    /// visible tab outside it, looking right first, and keeps the active tab visible otherwise.
    pub fn toggle_tab_group(
        &mut self,
        group_id: TabGroupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self.tab_groups.group_mut(group_id) else {
            return;
        };
        group.collapsed = !group.collapsed;
        if group.collapsed {
            self.tab_groups
                .selection
                .retain(|item_id| self.tab_groups.membership.get(item_id) != Some(&group_id));
            if let Some(range) = self.tab_group_range(group_id)
                && range.contains(&self.active_item_index)
                && let Some(index) = (range.end..self.items.len())
                    .chain((0..range.start).rev())
                    .find(|index| !self.is_tab_hidden(*index))
            {
                self.activate_item(index, true, true, window, cx);
            }
        }
        cx.emit(Event::TabGroupsChanged);
        cx.notify();
    }

    pub fn rename_tab_group(
        &mut self,
        group_id: TabGroupId,
        name: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if let Some(group) = self.tab_groups.group_mut(group_id) {
            group.name = name.into();
            cx.emit(Event::TabGroupsChanged);
            cx.notify();
        }
    }

    fn start_tab_group_rename(
        &mut self,
        group_id: TabGroupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(group) = self.tab_groups.group(group_id) else {
            return;
        };
        let Some(new_editor) = ERASED_EDITOR_FACTORY.get() else {
            log::error!("cannot rename tab group: no editor factory");
            return;
        };
        let name = group.name.clone();
        let editor = new_editor(window, cx);
        editor.set_text(&name, window, cx);
        editor.select_all(window, cx);

        let pane = cx.entity().downgrade();
        let subscription = editor.subscribe(
            Box::new(move |event, window, cx| {
                if event != ErasedEditorEvent::Blurred {
                    return;
                }
                // Let focus settle first, so a click that lands back in the editor keeps it open.
                let pane = pane.clone();
                window.defer(cx, move |window, cx| {
                    pane.update(cx, |pane, cx| {
                        let blurred = pane.tab_groups.rename.as_ref().is_some_and(|rename| {
                            rename.group_id == group_id
                                && !rename.editor.focus_handle(cx).is_focused(window)
                        });
                        if blurred {
                            pane.finish_tab_group_rename(true, window, cx);
                        }
                    })
                    .log_err();
                });
            }),
            window,
            cx,
        );
        editor.focus_handle(cx).focus(window, cx);
        self.tab_groups.rename = Some(TabGroupRename {
            group_id,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn finish_tab_group_rename(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.tab_groups.rename.take() else {
            return;
        };
        if save {
            let name = rename.editor.text(cx).trim().to_string();
            self.rename_tab_group(rename.group_id, name, cx);
        }
        if rename.editor.focus_handle(cx).is_focused(window) {
            self.focus_active_item(window, cx);
        }
        cx.notify();
    }

    /// Stable-sorts the tabs so that each group is contiguous, gathering a group's tabs at its
    /// first tab and keeping their relative order.
    fn make_tab_groups_contiguous(&mut self) {
        let mut first_index_by_group = HashMap::default();
        let sort_keys = self
            .items
            .iter()
            .enumerate()
            .map(
                |(index, item)| match self.tab_groups.membership.get(&item.item_id()) {
                    Some(group_id) => *first_index_by_group.entry(*group_id).or_insert(index),
                    None => index,
                },
            )
            .collect::<Vec<_>>();
        if sort_keys.is_sorted() {
            return;
        }

        let active_item_id = self.active_item().map(|item| item.item_id());
        let mut items = mem::take(&mut self.items)
            .into_iter()
            .zip(sort_keys)
            .collect::<Vec<_>>();
        items.sort_by_key(|(_, sort_key)| *sort_key);
        self.items = items.into_iter().map(|(item, _)| item).collect();
        if let Some(index) = active_item_id.and_then(|item_id| self.index_for_item_id(item_id)) {
            self.active_item_index = index;
        }
    }

    /// Updates the group of the tab that was just inserted or moved to `index`. A tab joins a
    /// group when it lands between two of its tabs, and keeps its own group while it stays next
    /// to the group's other tabs.
    pub(super) fn tab_group_item_moved(&mut self, index: usize) {
        let Some(item_id) = self.items.get(index).map(|item| item.item_id()) else {
            return;
        };
        let previous_group_id = self.tab_groups.membership.remove(&item_id);
        if !self.is_tab_pinned(index) {
            let group_id_at = |index: usize| self.tab_group_at(index).map(|group| group.id);
            let left = index.checked_sub(1).and_then(group_id_at);
            let right = group_id_at(index + 1);
            let group_id = if left.is_some() && left == right {
                left
            } else {
                previous_group_id.filter(|group_id| {
                    left == Some(*group_id)
                        || right == Some(*group_id)
                        || !self.tab_groups.membership.values().any(|id| id == group_id)
                })
            };
            if let Some(group_id) = group_id {
                self.tab_groups.membership.insert(item_id, group_id);
            }
        }
        self.tab_groups.remove_empty_groups();
    }

    /// Removes a closed, moved-away or pinned tab from its group and from the selection.
    pub(super) fn tab_group_item_removed(&mut self, item_id: EntityId) {
        self.tab_groups.selection.retain(|id| *id != item_id);
        if self.tab_groups.membership.remove(&item_id).is_some() {
            self.tab_groups.remove_empty_groups();
        }
    }

    /// Expands the group of a hidden tab that is about to become active, and drops the
    /// selection when the active tab changes, because the selection is anchored to it.
    pub(super) fn tab_groups_before_activate(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.is_tab_hidden(index)
            && let Some(group_id) = self.tab_group_at(index).map(|group| group.id)
            && let Some(group) = self.tab_groups.group_mut(group_id)
        {
            group.collapsed = false;
            cx.emit(Event::TabGroupsChanged);
        }
        let item_id = |index: usize| self.items.get(index).map(|item| item.item_id());
        if item_id(index) != item_id(self.active_item_index) {
            self.tab_groups.selection.clear();
        }
    }

    /// The tab that `ActivateNextItem` or `ActivatePreviousItem` moves to, skipping tabs hidden
    /// in collapsed groups.
    pub(super) fn adjacent_visible_tab_index(
        &self,
        forward: bool,
        wrap_around: bool,
    ) -> Option<usize> {
        let len = self.items.len();
        let mut index = self.active_item_index;
        for _ in 1..len {
            index = if forward {
                if index + 1 < len {
                    index + 1
                } else if wrap_around {
                    0
                } else {
                    return None;
                }
            } else if index > 0 {
                index - 1
            } else if wrap_around {
                len - 1
            } else {
                return None;
            };
            if !self.is_tab_hidden(index) {
                return Some(index);
            }
        }
        None
    }

    /// When closing the active tab at `closing`, prefers the nearest visible tab over the
    /// `candidate` if the candidate is hidden in a collapsed group.
    pub(super) fn visible_tab_index_for_close(&self, candidate: usize, closing: usize) -> usize {
        // A candidate equal to `closing` means the tab that slides into its place.
        let target = if candidate == closing {
            closing + 1
        } else {
            candidate
        };
        if target >= self.items.len() || !self.is_tab_hidden(target) {
            return candidate;
        }
        (closing + 1..self.items.len())
            .chain((0..closing).rev())
            .find(|index| !self.is_tab_hidden(*index))
            .unwrap_or(candidate)
    }

    /// The position of the unpinned tab at `index` among the tab bar's scrollable children,
    /// which also hold the group labels and leave out hidden tabs.
    pub(super) fn tab_bar_child_index(&self, index: usize) -> usize {
        if self.tab_groups.groups.is_empty() {
            return index - self.pinned_tab_count;
        }
        let mut child_index = 0;
        for index in self.pinned_tab_count..index {
            if self.tab_group_starting_at(index).is_some() {
                child_index += 1;
            }
            if !self.is_tab_hidden(index) {
                child_index += 1;
            }
        }
        if self.tab_group_starting_at(index).is_some() {
            child_index += 1;
        }
        child_index
    }

    fn restore_tab_groups(
        &mut self,
        groups: Vec<(SharedString, bool, Vec<EntityId>)>,
        cx: &mut Context<Self>,
    ) {
        for (name, collapsed, item_ids) in groups {
            let group_id = TabGroupId::next();
            for item_id in item_ids {
                if self
                    .index_for_item_id(item_id)
                    .is_some_and(|index| !self.is_tab_pinned(index))
                {
                    self.tab_groups.membership.insert(item_id, group_id);
                }
            }
            self.tab_groups.groups.push(TabGroup {
                id: group_id,
                name,
                collapsed,
            });
        }
        self.tab_groups.remove_empty_groups();
        self.make_tab_groups_contiguous();
        cx.notify();
    }

    /// Draws the group color bar and the selection highlight inside the tab at `index`.
    pub(super) fn render_tab_group_decorations(
        &self,
        index: usize,
        cx: &App,
    ) -> impl Iterator<Item = AnyElement> + use<> {
        let colors = cx.theme().colors();
        let is_selected = index != self.active_item_index
            && self
                .items
                .get(index)
                .is_some_and(|item| self.is_tab_selected(item.item_id()));
        let selection = is_selected.then(|| {
            div()
                .absolute()
                .inset_0()
                .bg(colors.element_selected.opacity(0.5))
                .into_any_element()
        });
        let group_bar = self
            .tab_group_at(index)
            .map(|_| render_group_bar(colors.text_accent));
        selection.into_iter().chain(group_bar)
    }

    /// Inserts each group's label before its first tab and leaves out hidden tabs.
    pub(super) fn render_tab_groups(
        &self,
        unpinned_tabs: Vec<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.tab_groups.groups.is_empty() {
            return unpinned_tabs;
        }
        let mut children = Vec::with_capacity(unpinned_tabs.len() + self.tab_groups.groups.len());
        let mut labeled_groups = HashSet::default();
        for (index, tab) in (self.pinned_tab_count..).zip(unpinned_tabs) {
            if let Some(group) = self.tab_group_at(index)
                && labeled_groups.insert(group.id)
            {
                children.push(self.render_tab_group_label(group, index, window, cx));
            }
            if !self.is_tab_hidden(index) {
                children.push(tab);
            }
        }
        children
    }

    fn render_tab_group_label(
        &self,
        group: &TabGroup,
        first_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group_id = group.id;
        let accent = cx.theme().colors().text_accent;
        let rename_editor = self
            .tab_groups
            .rename
            .as_ref()
            .filter(|rename| rename.group_id == group_id)
            .map(|rename| rename.editor.clone());
        let position = if first_index <= self.active_item_index {
            Ordering::Less
        } else {
            Ordering::Greater
        };

        let label = Tab::new(ElementId::NamedInteger("tab-group".into(), group_id.0))
            .position(TabPosition::Middle(position))
            .child(render_group_bar(accent))
            .map(|label| match rename_editor {
                Some(editor) => label.child(
                    div()
                        .w(rems(8.))
                        .child(editor.render(window, cx))
                        .on_action(cx.listener(|pane, _: &menu::Confirm, window, cx| {
                            pane.finish_tab_group_rename(true, window, cx)
                        }))
                        .on_action(cx.listener(|pane, _: &menu::Cancel, window, cx| {
                            pane.finish_tab_group_rename(false, window, cx)
                        })),
                ),
                None => label
                    .child(
                        Chip::new(group.label())
                            .label_size(LabelSize::Small)
                            .label_color(Color::Accent)
                            .icon(if group.collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .icon_color(Color::Accent)
                            .border_color(accent),
                    )
                    .on_click(cx.listener(move |pane, _, window, cx| {
                        pane.toggle_tab_group(group_id, window, cx)
                    })),
            });

        let pane = cx.entity().downgrade();
        right_click_menu(ElementId::NamedInteger("tab-group-menu".into(), group_id.0))
            .trigger(|_, _, _| label)
            .menu(move |window, cx| {
                let pane = pane.clone();
                ContextMenu::build(window, cx, move |menu, window, _| {
                    let Some(pane) = pane.upgrade() else {
                        return menu;
                    };
                    menu.entry(
                        "Rename Group",
                        None,
                        window.handler_for(&pane, move |pane, window, cx| {
                            pane.start_tab_group_rename(group_id, window, cx)
                        }),
                    )
                    .entry(
                        "Ungroup",
                        None,
                        window
                            .handler_for(&pane, move |pane, _, cx| pane.ungroup_tabs(group_id, cx)),
                    )
                    .entry(
                        "Close Group",
                        None,
                        window.handler_for(&pane, move |pane, window, cx| {
                            pane.close_tab_group(group_id, window, cx)
                        }),
                    )
                })
            })
            .into_any_element()
    }
}

fn render_group_bar(color: Hsla) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(px(2.))
        .bg(color)
        .into_any_element()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SerializedTabGroupItem {
    item_id: ItemId,
    group_id: u64,
    name: SharedString,
    collapsed: bool,
}

/// Collects the group of every grouped tab that the workspace restores, keyed by the same item
/// id that the workspace database stores for the tab.
pub(crate) fn serialize_tab_groups<'a>(
    panes: impl IntoIterator<Item = &'a Entity<Pane>>,
    cx: &App,
) -> Vec<SerializedTabGroupItem> {
    let mut rows = Vec::new();
    for pane in panes {
        let pane = pane.read(cx);
        for (index, item) in pane.items.iter().enumerate() {
            if let Some(group) = pane.tab_group_at(index)
                && item.to_serializable_item_handle(cx).is_some()
            {
                rows.push(SerializedTabGroupItem {
                    item_id: item.item_id().as_u64(),
                    group_id: group.id.0,
                    name: group.name.clone(),
                    collapsed: group.collapsed,
                });
            }
        }
    }
    rows
}

/// Replaces the workspace's stored groups. The first save of each session also prunes the rows
/// of workspaces that are no longer in the workspace database.
pub(crate) fn save_tab_groups(
    workspace_id: WorkspaceId,
    rows: Vec<SerializedTabGroupItem>,
    workspace_db: WorkspaceDb,
    cx: &App,
) -> impl Future<Output = ()> + Send + 'static {
    static PRUNED: AtomicBool = AtomicBool::new(false);
    let app_db = cx.try_global::<TabGroupDb>().cloned();
    async move {
        let db = TabGroupDb::connection(app_db);
        if !PRUNED.swap(true, AtomicOrdering::Relaxed) {
            let workspace_ids =
                workspace_db.select::<WorkspaceId>(sql!(SELECT workspace_id FROM workspaces));
            if let Some(workspace_ids) = workspace_ids.and_then(|mut select| select()).log_err() {
                db.prune(workspace_ids).await.log_err();
            }
        }
        db.save(workspace_id, rows).await.log_err();
    }
}

/// Restores a pane's groups once its items are restored. Restored items get new ids, so the
/// stored ids are mapped through the pane's serialized items, and rows for items that failed
/// to restore are skipped.
pub(crate) async fn restore_tab_groups(
    pane: &WeakEntity<Pane>,
    workspace_id: WorkspaceId,
    serialized_items: &[SerializedItem],
    items: &[Option<Box<dyn ItemHandle>>],
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let app_db = cx.update(|_, cx| cx.try_global::<TabGroupDb>().cloned())?;
    let rows = cx
        .background_spawn(async move { TabGroupDb::connection(app_db).load(workspace_id) })
        .await?;
    if rows.is_empty() {
        return Ok(());
    }

    let restored_item_ids = serialized_items
        .iter()
        .zip(items)
        .filter_map(|(serialized_item, item)| {
            Some((serialized_item.item_id, item.as_ref()?.item_id()))
        })
        .collect::<HashMap<_, _>>();
    let mut groups = Vec::<(u64, SharedString, bool, Vec<EntityId>)>::new();
    for row in rows {
        let Some(item_id) = restored_item_ids.get(&row.item_id).copied() else {
            continue;
        };
        match groups.iter_mut().find(|group| group.0 == row.group_id) {
            Some(group) => group.3.push(item_id),
            None => groups.push((row.group_id, row.name, row.collapsed, vec![item_id])),
        }
    }
    let groups = groups
        .into_iter()
        .map(|(_, name, collapsed, item_ids)| (name, collapsed, item_ids))
        .collect();
    pane.update(cx, |pane, cx| pane.restore_tab_groups(groups, cx))
}

#[derive(Clone)]
pub(crate) struct TabGroupDb(ThreadSafeConnection);

impl Global for TabGroupDb {}

impl std::ops::Deref for TabGroupDb {
    type Target = ThreadSafeConnection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Domain for TabGroupDb {
    const NAME: &str = "zedr_tab_groups";
    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE tab_group_items(
            workspace_id INTEGER NOT NULL,
            item_id INTEGER NOT NULL,
            group_id INTEGER NOT NULL,
            name TEXT NOT NULL,
            collapsed INTEGER NOT NULL,
            PRIMARY KEY(workspace_id, item_id)
        ) STRICT;
    )];
}

#[cfg(any(test, not(feature = "test-support")))]
struct TabGroupDbScope(String);

#[cfg(any(test, not(feature = "test-support")))]
impl TabGroupDbScope {
    fn new() -> Self {
        Self(format!("zedr-{}", db::RELEASE_CHANNEL.dev_name()))
    }
}

#[cfg(any(test, not(feature = "test-support")))]
impl db::DbScope for TabGroupDbScope {
    fn scope_name(&self) -> &str {
        &self.0
    }
}

/// Opened on first use, off the main thread, in its own file next to the workspace database.
#[cfg(not(any(test, feature = "test-support")))]
static TAB_GROUP_DB: LazyLock<TabGroupDb> = LazyLock::new(|| {
    TabGroupDb(gpui::block_on(db::open_db::<TabGroupDb>(
        &db::database_dir(),
        TabGroupDbScope::new(),
    )))
});

#[cfg(any(test, feature = "test-support"))]
static TAB_GROUP_DB: LazyLock<TabGroupDb> = LazyLock::new(TabGroupDb::test_new);

impl TabGroupDb {
    /// Tests give each app its own database; the app otherwise shares one.
    fn connection(app_db: Option<Self>) -> Self {
        app_db.unwrap_or_else(|| TAB_GROUP_DB.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_new() -> Self {
        let name = format!("zedr-tab-groups-{}", db::uuid::Uuid::new_v4());
        Self(gpui::block_on(db::open_test_db::<Self>(&name)))
    }

    async fn save(
        &self,
        workspace_id: WorkspaceId,
        rows: Vec<SerializedTabGroupItem>,
    ) -> Result<()> {
        self.write(move |connection| {
            connection.with_savepoint("save_tab_groups", || {
                connection.exec_bound(sql!(
                    DELETE FROM tab_group_items WHERE workspace_id = ?
                ))?(workspace_id)?;
                let mut insert = connection.exec_bound(sql!(
                    INSERT INTO tab_group_items (workspace_id, item_id, group_id, name, collapsed)
                    VALUES (?, ?, ?, ?, ?)
                ))?;
                for row in rows {
                    insert((
                        workspace_id,
                        row.item_id,
                        row.group_id,
                        row.name.as_ref(),
                        row.collapsed,
                    ))?;
                }
                Ok(())
            })
        })
        .await
    }

    fn load(&self, workspace_id: WorkspaceId) -> Result<Vec<SerializedTabGroupItem>> {
        let rows = self.select_bound::<WorkspaceId, (ItemId, u64, String, bool)>(sql!(
            SELECT item_id, group_id, name, collapsed FROM tab_group_items
            WHERE workspace_id = ?
        ))?(workspace_id)?;
        Ok(rows
            .into_iter()
            .map(
                |(item_id, group_id, name, collapsed)| SerializedTabGroupItem {
                    item_id,
                    group_id,
                    name: name.into(),
                    collapsed,
                },
            )
            .collect())
    }

    async fn prune(&self, workspace_ids: Vec<WorkspaceId>) -> Result<()> {
        self.write(move |connection| {
            let stored_workspace_ids = connection.select::<WorkspaceId>(sql!(
                SELECT DISTINCT workspace_id FROM tab_group_items
            ))?()?;
            let mut delete = connection.exec_bound::<WorkspaceId>(sql!(
                DELETE FROM tab_group_items WHERE workspace_id = ?
            ))?;
            for workspace_id in stored_workspace_ids {
                if !workspace_ids.contains(&workspace_id) {
                    delete(workspace_id)?;
                }
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::{any::Any, path::Path};

    use gpui::{
        EventEmitter, FocusHandle, Focusable as _, Modifiers, Render, TestAppContext,
        VisualTestContext,
    };
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use theme::LoadThemes;

    use super::*;
    use crate::{
        ActivateItem, ActivateNextItem, ActivatePreviousItem, DraggedTab, SplitDirection,
        Workspace,
        item::test::{TestItem, TestProjectItem},
        persistence::model::SerializedPaneGroup,
        register_serializable_item,
    };

    const TAB_SELECTORS: [&str; 6] = ["TAB-0", "TAB-1", "TAB-2", "TAB-3", "TAB-4", "TAB-5"];

    #[gpui::test]
    async fn test_shift_click_selects_tabs_from_active_tab(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D", "E"], cx);
        pane.update_in(cx, |pane, window, cx| pane.pin_tab_at(0, window, cx));
        cx.run_until_parked();
        activate(&pane, 2, cx);
        assert_tabs(&pane, &["A!", "B", "C*", "D", "E"], cx);

        click_tab(4, Modifiers::shift(), cx);
        assert_tabs(&pane, &["A!", "B", "C*", "D", "E"], cx);
        assert_eq!(selection(&pane, cx), &ids[2..=4]);

        // Pinned tabs are never selected.
        click_tab(0, Modifiers::shift(), cx);
        assert_eq!(selection(&pane, cx), &ids[1..=2]);

        click_tab(3, Modifiers::none(), cx);
        assert_tabs(&pane, &["A!", "B", "C", "D*", "E"], cx);
        assert!(selection(&pane, cx).is_empty());
    }

    #[gpui::test]
    async fn test_add_tabs_to_new_group_and_name_it(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        activate(&pane, 1, cx);
        click_tab(2, Modifiers::shift(), cx);

        // A selected tab's menu groups the whole selection, any other tab's only itself.
        let menu = pane.read_with(cx, |pane, _| pane.tab_group_menu(ids[2]).unwrap());
        assert_eq!(menu.item_ids, &ids[1..=2]);
        assert_eq!(menu.grouped_item_id, None);
        let other_menu = pane.read_with(cx, |pane, _| pane.tab_group_menu(ids[3]).unwrap());
        assert_eq!(other_menu.item_ids, &ids[3..=3]);

        let group_id = add_group(&pane, &menu.item_ids, cx);
        assert_tabs(&pane, &["A", "Group:B*", "Group:C", "D"], cx);
        assert!(selection(&pane, cx).is_empty());
        let menu = pane.read_with(cx, |pane, _| pane.tab_group_menu(ids[2]).unwrap());
        assert_eq!(menu.grouped_item_id, Some(ids[2]));

        // Enter saves the name and returns focus to the active tab.
        assert!(rename_editor_is_focused(&pane, cx));
        type_group_name(&pane, "Docs", cx);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_tabs(&pane, &["A", "Docs:B*", "Docs:C", "D"], cx);
        assert!(!is_renaming(&pane, cx));
        assert!(active_item_is_focused(&pane, cx));

        // Escape keeps the previous name.
        start_rename(&pane, group_id, cx);
        type_group_name(&pane, "Notes", cx);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
        assert_tabs(&pane, &["A", "Docs:B*", "Docs:C", "D"], cx);

        // Blurring saves the name, and an empty name shows as "Group".
        start_rename(&pane, group_id, cx);
        type_group_name(&pane, "  ", cx);
        pane.update_in(cx, |pane, window, cx| pane.focus_active_item(window, cx));
        cx.run_until_parked();
        assert!(!is_renaming(&pane, cx));
        assert_tabs(&pane, &["A", "Group:B*", "Group:C", "D"], cx);
    }

    #[gpui::test]
    async fn test_new_group_keeps_groups_contiguous(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D", "E"], cx);
        let g = add_named_group(&pane, &ids[1..=3], "G", cx);

        // Grouping the middle of a group moves the new group after the rest of it.
        add_named_group(&pane, &ids[2..=2], "H", cx);
        assert_tabs(&pane, &["A", "G:B", "G:D", "H:C", "E*"], cx);

        // A selection across a collapsed group skips its hidden tabs, which stay together.
        activate(&pane, 0, cx);
        toggle_group(&pane, g, cx);
        click_tab(4, Modifiers::shift(), cx);
        assert_eq!(selection(&pane, cx), vec![ids[0], ids[2], ids[4]]);
        let item_ids = selection(&pane, cx);
        add_named_group(&pane, &item_ids, "N", cx);
        assert_tabs(&pane, &["N:A*", "N:C", "N:E", "G:B~", "G:D~"], cx);
        assert_eq!(group_count(&pane, cx), 2);
    }

    #[gpui::test]
    async fn test_collapsing_group_activates_nearest_visible_tab(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        let g = add_named_group(&pane, &ids[1..=2], "G", cx);
        activate(&pane, 2, cx);

        click_group_label(g, cx);
        assert_tabs(&pane, &["A", "G:B~", "G:C~", "D*"], cx);
        click_group_label(g, cx);
        assert_tabs(&pane, &["A", "G:B", "G:C", "D*"], cx);

        // Without a tab on the right, the nearest tab on the left becomes active.
        close(&pane, ids[3], cx);
        activate(&pane, 2, cx);
        click_group_label(g, cx);
        assert_tabs(&pane, &["A*", "G:B~", "G:C~"], cx);

        // Without any tab outside the group, the active tab stays visible.
        click_group_label(g, cx);
        activate(&pane, 2, cx);
        close(&pane, ids[0], cx);
        click_group_label(g, cx);
        assert_tabs(&pane, &["G:B~", "G:C*"], cx);
        assert!(pane.read_with(cx, |pane, _| pane.tab_group_at(1).unwrap().collapsed));
    }

    #[gpui::test]
    async fn test_activating_hidden_tab_expands_its_group(cx: &mut TestAppContext) {
        let (workspace, pane, cx) = init_pane(cx).await;
        let items = add_test_items(&pane, &["A", "B", "C", "D"], cx);
        let ids = items.iter().map(|item| item.item_id()).collect::<Vec<_>>();
        let project_item = cx.update(|_, cx| TestProjectItem::new(1, "b.txt", cx));
        items[1]
            .to_any_view()
            .downcast::<TestItem>()
            .unwrap()
            .update(cx, |item, _| item.project_items = vec![project_item]);
        let g = add_named_group(&pane, &ids[1..=2], "G", cx);
        activate(&pane, 0, cx);

        toggle_group(&pane, g, cx);
        assert_tabs(&pane, &["A*", "G:B~", "G:C~", "D"], cx);
        cx.dispatch_action(ActivateItem(2));
        assert_tabs(&pane, &["A", "G:B", "G:C*", "D"], cx);

        // Opening an already open file.
        toggle_group(&pane, g, cx);
        assert_tabs(&pane, &["A", "G:B~", "G:C~", "D*"], cx);
        let project_path = cx.update(|_, cx| items[1].project_path(cx)).unwrap();
        pane.update_in(cx, |pane, window, cx| {
            pane.open_item(
                None,
                project_path,
                true,
                false,
                true,
                None,
                window,
                cx,
                Box::new(|_, _, _| unreachable!("the file is already open")),
            )
        });
        cx.run_until_parked();
        assert_tabs(&pane, &["A", "G:B*", "G:C", "D"], cx);

        // Activating through the workspace, as pickers and navigation do.
        toggle_group(&pane, g, cx);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(items[2].as_ref(), true, true, window, cx)
        });
        assert_tabs(&pane, &["A", "G:B", "G:C*", "D"], cx);
    }

    #[gpui::test]
    async fn test_next_and_previous_skip_collapsed_groups(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        let g = add_named_group(&pane, &ids[1..=2], "G", cx);
        activate(&pane, 0, cx);
        toggle_group(&pane, g, cx);

        cx.dispatch_action(ActivateNextItem::default());
        assert_tabs(&pane, &["A", "G:B~", "G:C~", "D*"], cx);
        cx.dispatch_action(ActivateNextItem::default());
        assert_tabs(&pane, &["A*", "G:B~", "G:C~", "D"], cx);
        cx.dispatch_action(ActivatePreviousItem::default());
        assert_tabs(&pane, &["A", "G:B~", "G:C~", "D*"], cx);
        cx.dispatch_action(ActivatePreviousItem::default());
        assert_tabs(&pane, &["A*", "G:B~", "G:C~", "D"], cx);
        cx.dispatch_action(ActivatePreviousItem { wrap_around: false });
        assert_tabs(&pane, &["A*", "G:B~", "G:C~", "D"], cx);
    }

    #[gpui::test]
    async fn test_inserted_tab_joins_group_between_its_tabs(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        add_named_group(&pane, &ids[1..=2], "G", cx);

        activate(&pane, 1, cx);
        add_items(&pane, &["X"], cx);
        assert_tabs(&pane, &["A", "G:B", "G:X*", "G:C", "D"], cx);

        activate(&pane, 3, cx);
        add_items(&pane, &["Y"], cx);
        assert_tabs(&pane, &["A", "G:B", "G:X", "G:C", "Y*", "D"], cx);
    }

    #[gpui::test]
    async fn test_dragged_tab_joins_and_leaves_groups(cx: &mut TestAppContext) {
        let (workspace, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D", "E"], cx);
        add_named_group(&pane, &ids[1..=3], "G", cx);

        // Into the group, then out past its end.
        drag_tab(&pane, &pane, 0, 2, cx);
        assert_tabs(&pane, &["G:B", "G:C", "G:A*", "G:D", "E"], cx);
        drag_tab(&pane, &pane, 3, 4, cx);
        assert_tabs(&pane, &["G:B", "G:C", "G:A", "E", "D*"], cx);

        // Within the group, a tab keeps its group.
        drag_tab(&pane, &pane, 0, 1, cx);
        assert_tabs(&pane, &["G:C", "G:B*", "G:A", "E", "D"], cx);

        // Moving to another pane leaves the group.
        let other_pane = workspace.update_in(cx, |workspace, window, cx| {
            workspace.split_pane(pane.clone(), SplitDirection::Right, window, cx)
        });
        add_items(&other_pane, &["X"], cx);
        drag_tab(&pane, &other_pane, 1, 0, cx);
        assert_tabs(&pane, &["G:C", "G:A", "E", "D*"], cx);
        assert_tabs(&other_pane, &["B*", "X"], cx);
    }

    #[gpui::test]
    async fn test_closed_and_pinned_tabs_leave_their_group(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        let g = add_named_group(&pane, &ids[1..=2], "G", cx);

        close(&pane, ids[1], cx);
        assert_tabs(&pane, &["A", "G:C", "D*"], cx);

        pane.update_in(cx, |pane, window, cx| pane.pin_tab_at(1, window, cx));
        cx.run_until_parked();
        assert_tabs(&pane, &["C!", "A", "D*"], cx);
        assert_eq!(group_count(&pane, cx), 0);
        assert!(pane.read_with(cx, |pane, _| pane.tab_group_menu(ids[2]).is_none()));

        // Closing a group closes its tabs, and the empty group disappears.
        let h = add_named_group(&pane, &ids[0..1], "H", cx);
        assert_ne!(g, h);
        pane.update_in(cx, |pane, window, cx| pane.close_tab_group(h, window, cx));
        cx.run_until_parked();
        assert_tabs(&pane, &["C!", "D*"], cx);
        assert_eq!(group_count(&pane, cx), 0);
    }

    #[gpui::test]
    async fn test_remove_from_group_and_ungroup(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        let g = add_named_group(&pane, &ids[0..=2], "G", cx);

        // A tab removed from the middle moves past the group so the group stays contiguous.
        pane.update(cx, |pane, cx| pane.remove_tab_from_group(ids[1], cx));
        assert_tabs(&pane, &["G:A", "G:C", "B", "D*"], cx);

        pane.update(cx, |pane, cx| pane.ungroup_tabs(g, cx));
        assert_tabs(&pane, &["A", "C", "B", "D*"], cx);
        assert_eq!(group_count(&pane, cx), 0);
    }

    #[gpui::test]
    async fn test_closing_active_tab_prefers_visible_tab(cx: &mut TestAppContext) {
        let (_, pane, cx) = init_pane(cx).await;
        let ids = add_items(&pane, &["A", "B", "C", "D"], cx);
        let g = add_named_group(&pane, &ids[1..=2], "G", cx);
        activate(&pane, 2, cx);
        activate(&pane, 0, cx);
        toggle_group(&pane, g, cx);

        // The most recent tab is hidden, so the nearest visible one becomes active instead.
        close(&pane, ids[0], cx);
        assert_tabs(&pane, &["G:B~", "G:C~", "D*"], cx);
    }

    #[gpui::test]
    async fn test_tab_groups_restore_with_workspace(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(register_serializable_item::<TestItem>);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let database = cx.update(|_, cx| WorkspaceDb::global(cx));
        let workspace_id = database.next_id().await.unwrap();
        workspace.update(cx, |workspace, _| workspace.set_database_id(workspace_id));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

        let ids = add_items(&pane, &["A", "B", "C", "D", "E"], cx);
        let docs = add_named_group(&pane, &ids[1..=2], "Docs", cx);
        add_group(&pane, &ids[3..=3], cx);
        activate(&pane, 4, cx);
        toggle_group(&pane, docs, cx);
        assert_tabs(&pane, &["A", "Docs:B~", "Docs:C~", "Group:D", "E*"], cx);

        let serialize = workspace.update_in(cx, |workspace, window, cx| {
            workspace.serialize_workspace_internal(window, cx)
        });
        serialize.await;
        let SerializedPaneGroup::Pane(mut serialized_pane) = database
            .workspace_for_id(workspace_id)
            .unwrap()
            .center_group
        else {
            panic!("expected a single pane");
        };

        // Restored test items have no labels.
        let restored_pane =
            restore_pane(&workspace, workspace_id, serialized_pane.clone(), cx).await;
        assert_tabs(&restored_pane, &["", "Docs:~", "Docs:~", "Group:", "*"], cx);
        let restored_ids = restored_pane.read_with(cx, |pane, _| {
            pane.items().map(|item| item.item_id()).collect::<Vec<_>>()
        });
        assert!(restored_ids.iter().all(|id| !ids.contains(id)));

        // Items that fail to restore are skipped, and the rest of their group comes back.
        serialized_pane.children[1].kind = "Unrestorable".into();
        let restored_pane = restore_pane(&workspace, workspace_id, serialized_pane, cx).await;
        assert_tabs(&restored_pane, &["", "Docs:~", "Group:", "*"], cx);
    }

    #[test]
    fn test_tab_groups_leave_workspace_database_unchanged() {
        let workspace_db = db::AppDatabase::test_new();
        let domains = workspace_db
            .0
            .select::<String>(sql!(SELECT domain FROM migrations))
            .unwrap()()
        .unwrap();
        assert!(domains.iter().any(|domain| domain == "WorkspaceDb"));
        assert!(!domains.iter().any(|domain| domain == TabGroupDb::NAME));
        let tables = workspace_db
            .0
            .select::<String>(sql!(SELECT name FROM sqlite_master WHERE type = "table"))
            .unwrap()()
        .unwrap();
        assert!(!tables.iter().any(|table| table.starts_with("tab_group")));

        let db_dir = Path::new("/db");
        assert_ne!(
            db::db_path(db_dir, TabGroupDbScope::new()),
            db::db_path(db_dir, *db::RELEASE_CHANNEL)
        );
        let tab_group_tables = TabGroupDb::test_new()
            .select::<String>(sql!(SELECT name FROM sqlite_master WHERE type = "table"))
            .unwrap()()
        .unwrap();
        assert!(
            tab_group_tables
                .iter()
                .any(|table| table == "tab_group_items")
        );
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(LoadThemes::JustBase, cx);
            cx.set_global(TabGroupDb::test_new());
            // Workspace tests can't depend on the editor crate.
            ERASED_EDITOR_FACTORY.set(new_test_name_editor).ok();
        });
    }

    async fn init_pane(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<Pane>, &mut VisualTestContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, None, cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        (workspace, pane, cx)
    }

    fn add_test_items(
        pane: &Entity<Pane>,
        labels: &[&str],
        cx: &mut VisualTestContext,
    ) -> Vec<Box<dyn ItemHandle>> {
        let items = pane.update_in(cx, |pane, window, cx| {
            labels
                .iter()
                .map(|label| {
                    let item: Box<dyn ItemHandle> =
                        Box::new(cx.new(|cx| TestItem::new(cx).with_label(label)));
                    pane.add_item(item.boxed_clone(), false, false, None, window, cx);
                    item
                })
                .collect()
        });
        cx.run_until_parked();
        items
    }

    fn add_items(
        pane: &Entity<Pane>,
        labels: &[&str],
        cx: &mut VisualTestContext,
    ) -> Vec<EntityId> {
        add_test_items(pane, labels, cx)
            .iter()
            .map(|item| item.item_id())
            .collect()
    }

    fn add_group(
        pane: &Entity<Pane>,
        item_ids: &[EntityId],
        cx: &mut VisualTestContext,
    ) -> TabGroupId {
        let group_id = pane
            .update_in(cx, |pane, window, cx| {
                pane.add_tabs_to_new_group(item_ids, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        group_id
    }

    fn add_named_group(
        pane: &Entity<Pane>,
        item_ids: &[EntityId],
        name: &str,
        cx: &mut VisualTestContext,
    ) -> TabGroupId {
        add_group(pane, item_ids, cx);
        type_group_name(pane, name, cx);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            pane.tab_groups
                .groups
                .iter()
                .find(|group| group.name == name)
                .unwrap()
                .id
        })
    }

    fn activate(pane: &Entity<Pane>, index: usize, cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            pane.activate_item(index, true, true, window, cx)
        });
        cx.run_until_parked();
    }

    fn toggle_group(pane: &Entity<Pane>, group_id: TabGroupId, cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            pane.toggle_tab_group(group_id, window, cx)
        });
        cx.run_until_parked();
    }

    fn close(pane: &Entity<Pane>, item_id: EntityId, cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item_id, SaveIntent::Skip, window, cx)
        })
        .detach();
        cx.run_until_parked();
    }

    fn click_tab(index: usize, modifiers: Modifiers, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(TAB_SELECTORS[index]).unwrap();
        cx.simulate_click(bounds.center(), modifiers);
        cx.run_until_parked();
    }

    fn click_group_label(group_id: TabGroupId, cx: &mut VisualTestContext) {
        let selector = format!("TAB-tab-group-{}", group_id.0);
        let bounds = cx.debug_bounds(selector.leak()).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn drag_tab(
        from_pane: &Entity<Pane>,
        to_pane: &Entity<Pane>,
        from_index: usize,
        to_index: usize,
        cx: &mut VisualTestContext,
    ) {
        let item = from_pane.read_with(cx, |pane, _| pane.items[from_index].boxed_clone());
        let dragged_tab = DraggedTab {
            pane: from_pane.clone(),
            item,
            ix: from_index,
            detail: 0,
            is_active: false,
        };
        to_pane.update_in(cx, |pane, window, cx| {
            pane.handle_tab_drop(&dragged_tab, to_index, false, window, cx)
        });
        cx.run_until_parked();
    }

    fn selection(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> Vec<EntityId> {
        pane.read_with(cx, |pane, _| pane.tab_groups.selection.clone())
    }

    fn group_count(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> usize {
        pane.read_with(cx, |pane, _| pane.tab_groups.groups.len())
    }

    fn is_renaming(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> bool {
        pane.read_with(cx, |pane, _| pane.tab_groups.rename.is_some())
    }

    fn start_rename(pane: &Entity<Pane>, group_id: TabGroupId, cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            pane.start_tab_group_rename(group_id, window, cx)
        });
        cx.run_until_parked();
        assert!(rename_editor_is_focused(pane, cx));
    }

    fn type_group_name(pane: &Entity<Pane>, name: &str, cx: &mut VisualTestContext) {
        pane.update_in(cx, |pane, window, cx| {
            let editor = pane.tab_groups.rename.as_ref().unwrap().editor.clone();
            editor.set_text(name, window, cx);
        });
    }

    fn rename_editor_is_focused(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> bool {
        pane.update_in(cx, |pane, window, cx| {
            pane.tab_groups
                .rename
                .as_ref()
                .is_some_and(|rename| rename.editor.focus_handle(cx).is_focused(window))
        })
    }

    fn active_item_is_focused(pane: &Entity<Pane>, cx: &mut VisualTestContext) -> bool {
        pane.update_in(cx, |pane, window, cx| {
            pane.active_item()
                .is_some_and(|item| item.item_focus_handle(cx).contains_focused(window, cx))
        })
    }

    /// Lists each tab as `group:label`, with `~` when hidden, `*` when active and `!` when pinned.
    #[track_caller]
    fn assert_tabs(pane: &Entity<Pane>, expected: &[&str], cx: &mut VisualTestContext) {
        let actual = pane.read_with(cx, |pane, cx| {
            pane.items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let label = item
                        .to_any_view()
                        .downcast::<TestItem>()
                        .unwrap()
                        .read(cx)
                        .label
                        .clone();
                    let mut state = match pane.tab_group_at(index) {
                        Some(group) => format!("{}:{label}", group.label()),
                        None => label,
                    };
                    if pane.is_tab_hidden(index) {
                        state.push('~');
                    }
                    if index == pane.active_item_index {
                        state.push('*');
                    }
                    if pane.is_tab_pinned(index) {
                        state.push('!');
                    }
                    state
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(actual, expected);
    }

    async fn restore_pane(
        workspace: &Entity<Workspace>,
        workspace_id: WorkspaceId,
        serialized_pane: crate::persistence::model::SerializedPane,
        cx: &mut VisualTestContext,
    ) -> Entity<Pane> {
        let (pane, task) = workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.add_pane(window, cx);
            let weak_pane = pane.downgrade();
            let project = workspace.project().clone();
            let workspace = cx.entity().downgrade();
            let task = window.spawn(cx, async move |cx| {
                serialized_pane
                    .deserialize_to(&project, &weak_pane, workspace_id, workspace, cx)
                    .await
            });
            (pane, task)
        });
        task.await.unwrap();
        cx.run_until_parked();
        pane
    }

    struct TestNameEditor {
        text: String,
        focus_handle: FocusHandle,
        _blur: Subscription,
    }

    impl EventEmitter<ErasedEditorEvent> for TestNameEditor {}

    impl Render for TestNameEditor {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.focus_handle)
                .child(self.text.clone())
        }
    }

    struct TestErasedEditor(Entity<TestNameEditor>);

    fn new_test_name_editor(window: &mut Window, cx: &mut App) -> Arc<dyn ErasedEditor> {
        Arc::new(TestErasedEditor(cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            let blur = cx.on_blur(&focus_handle, window, |_, _, cx| {
                cx.emit(ErasedEditorEvent::Blurred)
            });
            TestNameEditor {
                text: String::new(),
                focus_handle,
                _blur: blur,
            }
        })))
    }

    impl ErasedEditor for TestErasedEditor {
        fn text(&self, cx: &App) -> String {
            self.0.read(cx).text.clone()
        }

        fn set_text(&self, text: &str, _: &mut Window, cx: &mut App) {
            self.0.update(cx, |editor, cx| {
                editor.text = text.to_string();
                cx.notify();
            });
        }

        fn clear(&self, window: &mut Window, cx: &mut App) {
            self.set_text("", window, cx);
        }

        fn set_placeholder_text(&self, _: &str, _: &mut Window, _: &mut App) {}

        fn move_selection_to_end(&self, _: &mut Window, _: &mut App) {}

        fn select_all(&self, _: &mut Window, _: &mut App) {}

        fn set_masked(&self, _: bool, _: &mut Window, _: &mut App) {}

        fn set_read_only(&self, _: bool, _: &mut App) {}

        fn set_multiline(&self, _: Option<usize>, _: &mut Window, _: &mut App) {}

        fn focus_handle(&self, cx: &App) -> FocusHandle {
            self.0.focus_handle(cx)
        }

        fn subscribe(
            &self,
            mut callback: Box<dyn FnMut(ErasedEditorEvent, &mut Window, &mut App) + 'static>,
            window: &mut Window,
            cx: &mut App,
        ) -> Subscription {
            window.subscribe(&self.0, cx, move |_, event, window, cx| {
                callback(*event, window, cx)
            })
        }

        fn render(&self, _: &mut Window, _: &App) -> AnyElement {
            self.0.clone().into_any_element()
        }

        fn as_any(&self) -> &dyn Any {
            &self.0
        }
    }

    impl gpui::Focusable for TestNameEditor {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }
}
