use std::{ops::Range, sync::atomic::Ordering};

use db::{
    query,
    sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use editor::Editor;
use gpui::{
    App, AppContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Subscription, Task, TaskExt as _, WeakEntity, actions,
};
use language::Buffer;
use picker::Picker;

use project::ProjectPath;
use settings::SeedQuerySetting;
use text::Anchor;
use ui::Window;
use workspace::{DismissDecision, ItemHandle, ModalView, Workspace, WorkspaceDb, WorkspaceId};

mod delegate;
mod render;
mod sources;
use delegate::{Delegate, matches_to_multibuffer};
use util::ResultExt as _;

use crate::{
    ProjectSearchView, SearchOptions, project_search::QuerySeed,
    text_finder::delegate::PopulateProjectSearch,
};

actions!(
    text_finder,
    [
        ToProjectSearch,
        Fold,
        Unfold,
        ToggleFoldAll,
        BufferLines,
        GrepOpenBuffers,
        GrepWord,
        GrepWorktree,
        GrepWordInWorktree,
        Todos,
        Fixmes,
        JumpList,
        UndoHistory,
        ResultLocations,
        FileResultLocations
    ]
);

pub struct TextFinder {
    picker: Entity<Picker<Delegate>>,
    workspace_id: Option<WorkspaceId>,
    _subscription: Subscription,
}

/// Persists the query and active filters of the just-closed Text Finder in the per-project
/// database, keyed by workspace so the search is restored only for the project it was run in
/// (mirrors JetBrains' per-project find history). The row is removed automatically when its
/// workspace is deleted, via the `ON DELETE CASCADE` foreign key. Workspaces without a database
/// id (not yet persisted) don't participate.
pub struct TextFinderDb(ThreadSafeConnection);

impl Domain for TextFinderDb {
    const NAME: &str = stringify!(TextFinderDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE text_finder_queries (
            workspace_id INTEGER PRIMARY KEY,
            query TEXT NOT NULL,
            search_options INTEGER NOT NULL DEFAULT 0,
            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
            ON DELETE CASCADE
        ) STRICT;
    )];
}

db::static_connection!(TextFinderDb, [WorkspaceDb]);

impl TextFinderDb {
    query! {
        pub async fn set_last_search(workspace_id: WorkspaceId, query: String, search_options: i64) -> Result<()> {
            INSERT INTO text_finder_queries (workspace_id, query, search_options)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(workspace_id) DO UPDATE SET query = ?2, search_options = ?3
        }
    }

    query! {
        pub fn last_search(workspace_id: WorkspaceId) -> Result<Option<(String, i64)>> {
            SELECT query, search_options
            FROM text_finder_queries
            WHERE workspace_id = ?1
        }
    }
}

/// A query to pre-populate the Text Finder with, plus the search filters to restore alongside
/// it. `options` carries the workspace's last-used filters when there are any persisted; it is
/// `None` only the first time the finder is used in a workspace, leaving the filters at their
/// setting-derived defaults.
#[derive(Default)]
pub(crate) struct SearchSeed {
    query: Option<QuerySeed>,
    options: Option<SearchOptions>,
}

fn store_last_search(
    workspace_id: Option<WorkspaceId>,
    query: String,
    options: SearchOptions,
    cx: &App,
) {
    let Some(workspace_id) = workspace_id else {
        return;
    };
    let db = TextFinderDb::global(cx);
    let search_options = options.bits() as i64;
    db::write_and_log(cx, move || async move {
        db.set_last_search(workspace_id, query, search_options)
            .await
    });
}

fn load_last_search(workspace_id: Option<WorkspaceId>, cx: &App) -> Option<SearchSeed> {
    let (query, search_options) = TextFinderDb::global(cx)
        .last_search(workspace_id?)
        .log_err()
        .flatten()?;
    Some(SearchSeed {
        query: (!query.is_empty()).then(|| QuerySeed::Query(query)),
        options: Some(SearchOptions::from_bits_truncate(search_options as u8)),
    })
}

pub fn init(cx: &mut App) {
    cx.observe_new(TextFinder::register).detach();
}

impl TextFinder {
    fn register(
        workspace: &mut Workspace,
        _window: Option<&mut Window>,
        _: &mut Context<Workspace>,
    ) {
        workspace
            .register_action(|w, _: &UndoHistory, window, cx| sources::undo_history(w, window, cx));
        workspace.register_action(|w, _: &ResultLocations, window, cx| {
            sources::result_locations(w, false, window, cx)
        });
        workspace.register_action(|w, _: &FileResultLocations, window, cx| {
            sources::result_locations(w, true, window, cx)
        });
        workspace.register_action(|workspace, _: &BufferLines, window, cx| {
            sources::buffer_lines(workspace, window, cx)
        });
        workspace.register_action(|workspace, _: &JumpList, window, cx| {
            sources::jumps(workspace, window, cx)
        });
        workspace.register_action(|workspace, _: &GrepOpenBuffers, window, cx| {
            let buffers = workspace
                .items_of_type::<Editor>(cx)
                .filter_map(|e| e.read(cx).buffer().read(cx).as_singleton())
                .collect();
            let seed = Self::seed_query(workspace, window, cx);
            Self::open_scoped(seed, Some(buffers), None, window, cx).detach();
        });
        workspace.register_action(|workspace, _: &GrepWord, window, cx| {
            Self::grep(workspace, true, false, window, cx)
        });
        workspace.register_action(|workspace, _: &GrepWorktree, window, cx| {
            Self::grep(workspace, false, true, window, cx)
        });
        workspace.register_action(|workspace, _: &GrepWordInWorktree, window, cx| {
            Self::grep(workspace, true, true, window, cx)
        });
        workspace.register_action(|_, _: &Todos, window, cx| Self::find_todos(false, window, cx));
        workspace.register_action(|_, _: &Fixmes, window, cx| Self::find_todos(true, window, cx));
        pub use zed_actions::text_finder::Toggle;
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            let Some(text_picker) = workspace.active_modal::<Self>(cx) else {
                let seed_query = Self::seed_query(workspace, window, cx);
                Self::open(seed_query, window, cx).detach();
                return;
            };

            text_picker.update(cx, |text_picker, cx| {
                text_picker.picker.update(cx, |picker, cx| {
                    picker.cycle_selection(window, cx);
                });
            })
        });
    }

    pub fn open_from_project_search<T: 'static>(
        project_search_view: Entity<ProjectSearchView>,
        window: &mut Window,
        cx: &mut Context<T>,
    ) -> Task<()> {
        let project_search_item_id = project_search_view.entity_id();
        cx.spawn_in(window, async move |_, cx| {
            let workspace =
                project_search_view.read_with(cx, |view, _| WeakEntity::clone(&view.workspace));
            let delegate = Delegate::new_from_project_search(project_search_view, cx).await;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    remove_project_search_tab(project_search_item_id, workspace, window, cx);
                    let workspace_id = workspace.database_id();
                    workspace.toggle_modal(window, cx, |window, cx| {
                        Self::new(delegate, SearchSeed::default(), workspace_id, window, cx)
                    });
                })
                .ok();
        })
    }

    /// Transition this text finder into a project search tab, carrying over the
    /// current results (and any in-progress search stream) instead of re-running
    /// the search. Inverse of [`Self::open_from_project_search`].
    fn to_project_search(
        &mut self,
        _: &ToProjectSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picker = Entity::clone(&self.picker);
        let workspace = self.weak_workspace(cx);

        let connected_task = self.take_search_task(cx);
        let project_search_view = self.project_search_view(cx);
        let query = picker.read(cx).delegate.active_query.clone();
        let search_options = picker.read(cx).delegate.search_options;

        cx.spawn_in(window, async move |this, cx| {
            let search_stream = connected_task.unwrap_or(gpui::Task::ready(None)).await;
            let matches =
                picker.update(cx, |picker, _| std::mem::take(&mut picker.delegate.matches));

            project_search_view
                .update_in(cx, |view, window, cx| {
                    view.adopt_text_finder_state(search_options, query, window, cx);
                })
                .log_err();

            this.update(cx, |_, cx| cx.emit(DismissEvent)).log_err();
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.add_item_to_active_pane(
                        Box::new(project_search_view.clone()),
                        None,
                        true, // focus item
                        window,
                        cx,
                    );
                })
                .log_err();

            if let PopulateProjectSearch::SupersededByNewSearch =
                matches_to_multibuffer(&project_search_view, &matches, cx).await
            {
                return;
            }

            if let Some(stream) = search_stream {
                project_search_view.update(cx, |view, cx| {
                    view.entity
                        .update(cx, |search, cx| search.hook_up_ongoing_search(stream, cx));
                });
            }
        })
        .detach();
    }

    fn split_left(
        &mut self,
        _: &workspace::pane::SplitLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_split(workspace::SplitDirection::Left, window, cx);
    }

    fn split_right(
        &mut self,
        _: &workspace::pane::SplitRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_split(workspace::SplitDirection::Right, window, cx);
    }

    fn split_up(
        &mut self,
        _: &workspace::pane::SplitUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_split(workspace::SplitDirection::Up, window, cx);
    }

    fn split_down(
        &mut self,
        _: &workspace::pane::SplitDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_in_split(workspace::SplitDirection::Down, window, cx);
    }

    fn fold(&mut self, _: &Fold, _window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.set_selected_group_collapsed(true, cx);
        });
    }

    fn unfold(&mut self, _: &Unfold, _window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.set_selected_group_collapsed(false, cx);
        });
    }

    fn toggle_fold_all(&mut self, _: &ToggleFoldAll, _window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.toggle_all_collapsed(cx);
        });
    }

    fn open_in_split(
        &mut self,
        direction: workspace::SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            picker.delegate.open_in_split(direction, window, cx);
        });
    }

    fn weak_workspace(&self, cx: &App) -> WeakEntity<Workspace> {
        let workspace = WeakEntity::clone(
            &self
                .picker
                .read(cx)
                .delegate
                .project_search_view
                .read(cx)
                .workspace,
        );
        workspace
    }

    fn take_search_task(
        &self,
        cx: &mut App,
    ) -> Option<Task<Option<project::SearchResults<project::search::SearchResult>>>> {
        self.picker
            .read(cx)
            .delegate
            .text_finder_turning_into_project_search
            .store(true, Ordering::Relaxed);
        self.picker
            .update(cx, |p, _| p.delegate.in_progress_search.take_connected())
    }

    /// Guess the query the user probably wants for pre-populating the search input. The last
    /// filters are restored even when there's no query to seed.
    fn seed_query(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> SearchSeed {
        let last_search = load_last_search(workspace.database_id(), cx);
        let options = last_search.as_ref().and_then(|seed| seed.options);

        let query = Self::active_item_query(workspace, window, cx)
            .or_else(|| last_search.and_then(|seed| seed.query));

        SearchSeed { query, options }
    }

    /// The query to seed from the focused or active item, if any.
    ///
    /// The focused pane's item is consulted before the active center pane's, so invoking the
    /// finder from a dock (e.g. with a selection in the terminal) seeds from that item even when
    /// an editor with its own selection is active in the center — the selection the user made
    /// last is the one next to the focus. When the focused item has nothing to offer (say, a
    /// focused terminal without a selection), the center item is tried so an editor selection
    /// still seeds.
    fn active_item_query(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<QuerySeed> {
        let focused_item = workspace.focused_pane(window, cx).read(cx).active_item();
        let active_item = workspace
            .active_item(cx)
            .filter(|active| match &focused_item {
                Some(focused) => focused.item_id() != active.item_id(),
                None => true,
            });

        focused_item
            .into_iter()
            .chain(active_item)
            .find_map(|item| Self::item_query(workspace, item.as_ref(), window, cx))
    }

    /// The query to seed from one item, if any.
    ///
    /// Only an explicit selection seeds from the item; the bare word under the cursor is
    /// ignored. Confirming a match jumps to (and places the cursor on) it, so seeding from the
    /// cursor on reopen would clobber the search you were in the middle of, whereas a deliberate
    /// selection (e.g. a double-click) is a clear signal to search for that text.
    fn item_query(
        workspace: &mut Workspace,
        item: &dyn ItemHandle,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Option<QuerySeed> {
        if let Some(project_search) = item.downcast::<ProjectSearchView>() {
            let query = project_search.read(cx).search_query_text(cx);
            if !query.is_empty() {
                return Some(QuerySeed::Query(query));
            }
        }

        if let Some(query) = crate::project_search::buffer_search_query(workspace, item, cx) {
            return Some(QuerySeed::Query(query));
        }

        if let Some(searchable_item) = item.to_searchable_item_handle(cx) {
            let query =
                searchable_item.query_suggestion(Some(SeedQuerySetting::Selection), window, cx);
            if !query.is_empty() {
                return Some(QuerySeed::Text(query));
            }
        }

        None
    }

    fn grep(
        workspace: &mut Workspace,
        word: bool,
        current_root: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let seed = if word {
            let query = workspace
                .active_item(cx)
                .and_then(|item| item.to_searchable_item_handle(cx))
                .map(|item| item.query_suggestion(Some(SeedQuerySetting::Always), window, cx))
                .unwrap_or_default();
            SearchSeed {
                query: Some(QuerySeed::Text(query)),
                options: None,
            }
        } else {
            Self::seed_query(workspace, window, cx)
        };
        let project = workspace.project().read(cx);
        let root = (current_root && project.visible_worktrees(cx).count() > 1)
            .then(|| {
                let (worktree, _) =
                    project.find_worktree(&project.active_project_directory(cx)?, cx)?;
                Some(format!(
                    "{}/**",
                    globset::escape(worktree.read(cx).root_name().as_unix_str())
                ))
            })
            .flatten();
        Self::open_scoped(seed, None, root, window, cx).detach();
    }

    fn find_todos(fixes_only: bool, window: &mut Window, cx: &mut Context<Workspace>) {
        let pattern = if fixes_only {
            r"\b(TODO|FIX|FIXME):"
        } else {
            r"\b(TODO|FIX|FIXME|BUG|FIXIT|ISSUE|HACK|WARN|WARNING|XXX|PERF|OPTIM|PERFORMANCE|OPTIMIZE|NOTE|INFO|TEST|TESTING|PASSED|FAILED):"
        };
        let seed = SearchSeed {
            query: Some(QuerySeed::Query(pattern.into())),
            options: Some(SearchOptions::REGEX | SearchOptions::CASE_SENSITIVE),
        };
        Self::open(seed, window, cx).detach();
    }

    pub(crate) fn open(
        seed_query: SearchSeed,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<()> {
        Self::open_scoped(seed_query, None, None, window, cx)
    }

    fn open_scoped(
        seed_query: SearchSeed,
        buffers: Option<Vec<Entity<Buffer>>>,
        root: Option<String>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<()> {
        cx.spawn_in(window, async move |workspace, cx| {
            let Ok(delegate_task) = workspace.update_in(cx, |workspace, window, cx| {
                Delegate::new(workspace, window, cx)
            }) else {
                return;
            };

            let mut delegate = delegate_task.await;
            delegate.search_buffers = buffers;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    if let Some(root) = root {
                        delegate
                            .project_search_view
                            .update(cx, |search, cx| search.set_included_files(root, window, cx));
                    }
                    let workspace_id = workspace.database_id();
                    workspace.toggle_modal(window, cx, |window, cx| {
                        Self::new(delegate, seed_query, workspace_id, window, cx)
                    });
                })
                .ok();
        })
    }

    fn new(
        delegate: Delegate,
        seed_query: SearchSeed,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = delegate.project(cx).clone();
        let languages = project.read(cx).languages().clone();
        let preview = picker_preview::editor_preview(project, window, cx);
        let query_editor = cx.new(|cx| Editor::single_line(window, cx));
        let erased_query_editor = query_editor.update(cx, |editor, cx| editor.erased(cx));
        let picker = cx.new(|cx| {
            Picker::list_with_preview_and_query_editor(
                delegate,
                preview,
                erased_query_editor,
                window,
                cx,
            )
        });
        let picker_weak = picker.downgrade();
        let picker_focus_handle = picker.focus_handle(cx);
        picker.update(cx, |picker, cx| {
            picker.delegate.focus_handle = picker_focus_handle.clone();
            picker.delegate.query_editor = Some(query_editor);
            picker.delegate.hook_up_any_ongoing_search(picker_weak, cx);
            // Restore filters before seeding the query so the initial search runs with them.
            if let Some(options) = seed_query.options {
                picker.delegate.search_options = options;
            }
            if let Some(query) = seed_query.query {
                let query = query.into_query(picker.delegate.search_options);
                picker.set_query(&query, window, cx);
                picker.select_query(window, cx);
            }
        });
        cx.spawn({
            let picker = picker.downgrade();
            async move |_, cx| {
                use anyhow::Context as _;

                let regex_language = languages
                    .language_for_name("regex")
                    .await
                    .context("loading regex language")?;
                picker
                    .update(cx, |picker, cx| {
                        picker.delegate.regex_language = Some(regex_language);
                        picker.delegate.adjust_query_regex_language(cx);
                    })
                    .ok();
                anyhow::Ok(())
            }
        })
        .detach_and_log_err(cx);
        let subscription = cx.subscribe(&picker, |_, _, _: &DismissEvent, cx| {
            cx.emit(DismissEvent);
        });

        Self {
            picker,
            workspace_id,
            _subscription: subscription,
        }
    }

    fn toggle_search_option(
        &mut self,
        options: SearchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.picker.update(cx, |picker, cx| {
            delegate::toggle_search_option(picker, options, window, cx);
        });
    }

    fn project_search_view(&self, cx: &mut App) -> Entity<ProjectSearchView> {
        Entity::clone(&self.picker.read(cx).delegate.project_search_view)
    }
}

fn remove_project_search_tab(
    project_search_item_id: gpui::EntityId,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<'_, Workspace>,
) {
    if let Some(pane) = workspace.pane_for_item_id(project_search_item_id) {
        pane.update(cx, |pane, cx| {
            pane.remove_item(project_search_item_id, false, false, window, cx);
        });
    }
}

impl ModalView for TextFinder {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        let picker = self.picker.read(cx);
        let query = picker.query(cx);
        let options = picker.delegate.search_options;
        store_last_search(self.workspace_id, query, options, cx);
        DismissDecision::Dismiss(true)
    }
}

impl EventEmitter<DismissEvent> for TextFinder {}

impl Focusable for TextFinder {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.read(cx).focus_handle(cx)
    }
}

#[derive(Clone)]
pub struct SearchMatch {
    pub path: ProjectPath,
    pub buffer: Entity<Buffer>,
    pub anchor_range: Range<Anchor>,
    pub range: Range<usize>,
    pub match_start_byte_column: u32,
    pub line_number: u32,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{TestAppContext, VisualTestContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::MultiWorkspace;

    use super::delegate::toggle_search_option;
    use super::*;
    use crate::ToggleCaseSensitive;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());

            theme_settings::init(theme::LoadThemes::JustBase, cx);

            editor::init(cx);
            crate::init(cx);
        });
    }

    #[gpui::test]
    async fn test_source_picker_actions_preserve_origin_and_promote_results(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/dir"),
            json!({"one.rs":"origin\n// TODO: one\n// other", "two.rs":"// TODO: two"}),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let worktree = project.read_with(cx, |p, cx| p.worktrees(cx).next().unwrap().read(cx).id());
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let origin = workspace
            .update_in(cx, |w, window, cx| {
                w.open_path(
                    (worktree, util::rel_path::rel_path("one.rs")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap()
            .downcast::<Editor>()
            .unwrap();
        let state = |cx: &mut VisualTestContext| {
            origin.update(cx, |e, cx| {
                (e.selections.newest_anchor().head(), e.scroll_position(cx))
            })
        };
        let before = state(cx);
        cx.dispatch_action(BufferLines);
        cx.simulate_input("other");
        cx.run_until_parked();
        assert!(cx.debug_bounds("navigation-new-tab").is_some());
        cx.dispatch_action(picker::ScrollPreviewDown);
        cx.dispatch_action(menu::Cancel);
        assert_eq!(state(cx), before);
        cx.dispatch_action(BufferLines);
        cx.simulate_input("other");
        cx.run_until_parked();
        cx.dispatch_action(picker::OpenInNewTab);
        cx.run_until_parked();
        let selected = workspace.read_with(cx, |w, cx| w.active_item_as::<Editor>(cx).unwrap());
        assert_eq!(selected, origin);
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace.items(cx).count()),
            1
        );
        selected.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor
                    .selections
                    .newest::<language::Point>(&snapshot)
                    .head()
                    .row,
                2
            );
        });
        let selected_state = state(cx);
        for action in [
            Box::new(JumpList) as Box<dyn gpui::Action>,
            Box::new(UndoHistory),
            Box::new(ResultLocations),
            Box::new(FileResultLocations),
        ] {
            cx.update(|window, cx| window.dispatch_action(action, cx));
            cx.run_until_parked();
            assert!(cx.debug_bounds("navigation-new-tab").is_some());
            cx.dispatch_action(menu::Cancel);
            assert_eq!(state(cx), selected_state);
        }

        let buffer = origin.read_with(cx, |editor, cx| editor.active_buffer(cx).unwrap());
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..6, "edited")], None, cx);
        });
        cx.dispatch_action(UndoHistory);
        cx.run_until_parked();
        cx.dispatch_action(picker::OpenInNewTab);
        cx.run_until_parked();
        workspace.read_with(cx, |w, cx| {
            let patch = w.active_item_as::<Editor>(cx).unwrap();
            assert!(patch.read(cx).read_only(cx));
            let patch = patch.read(cx).text(cx);
            assert!(
                patch.contains("-origin") && patch.contains("+edited"),
                "{patch}"
            );
            assert!(buffer.read(cx).text().starts_with("edited"));
        });

        let before = state(cx);
        cx.dispatch_action(Todos);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        let finder = workspace.read_with(cx, |w, cx| w.active_modal::<TextFinder>(cx).unwrap());
        finder.read_with(cx, |finder, cx| {
            assert_eq!(finder.picker.read(cx).delegate.matches.len(), 2)
        });
        let button = cx.debug_bounds("navigation-new-tab").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::none());
        cx.run_until_parked();
        let search = workspace.read_with(cx, |w, cx| {
            w.active_item_as::<ProjectSearchView>(cx).unwrap()
        });
        search.read_with(cx, |view, cx| {
            assert_eq!(
                view.results_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .all_buffers_iter()
                    .count(),
                2
            )
        });
        assert_eq!(state(cx), before);
    }

    /// Dismissal can be initiated from inside a workspace update: workspace-level
    /// action handlers (e.g. buffer search's `SearchActionsRegistrar`) call
    /// `Workspace::hide_modal` while the workspace entity is leased, which runs
    /// `on_before_dismiss` synchronously under that lease. Reading the workspace
    /// entity there panics with "cannot read workspace::Workspace while it is
    /// already being updated", so this test dismisses the finder the same way.
    #[gpui::test]
    async fn test_dismiss_from_within_workspace_update(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/dir"), json!({"one.rs": "const ONE: usize = 1;"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let seed_query = SearchSeed {
            query: Some(QuerySeed::Query("ONE".to_string())),
            options: None,
        };
        workspace
            .update_in(cx, |_, window, cx| TextFinder::open(seed_query, window, cx))
            .await;

        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_modal::<TextFinder>(cx).is_some());
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
        });

        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_modal::<TextFinder>(cx).is_none());
        });
    }

    #[gpui::test]
    async fn test_clearing_query_does_not_restore_previous_query(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/dir"), json!({"one.rs": "const ONE: usize = 1;"}))
            .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let persistence_task = workspace.update_in(cx, |workspace, window, cx| {
            workspace.flush_serialization(window, cx)
        });
        persistence_task.await;

        let initial_query = "unique_search_query";
        let seed_query = SearchSeed {
            query: Some(QuerySeed::Query(initial_query.to_string())),
            options: None,
        };
        workspace
            .update_in(cx, |_, window, cx| TextFinder::open(seed_query, window, cx))
            .await;
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
        });
        cx.run_until_parked();

        let seed_query = workspace.update_in(cx, |workspace, window, cx| {
            TextFinder::seed_query(workspace, window, cx)
        });
        assert!(matches!(
            &seed_query.query,
            Some(QuerySeed::Query(query)) if query == initial_query
        ));
        workspace
            .update_in(cx, |_, window, cx| TextFinder::open(seed_query, window, cx))
            .await;

        let picker = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<TextFinder>(cx)
                .expect("Text Finder should be open")
                .read(cx)
                .picker
                .clone()
        });
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("", window, cx);
        });
        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.hide_modal(window, cx));
        });
        cx.run_until_parked();

        let seed_query = workspace.update_in(cx, |workspace, window, cx| {
            TextFinder::seed_query(workspace, window, cx)
        });
        assert!(seed_query.query.is_none());
    }

    #[gpui::test]
    async fn test_selection_seed_escaped_and_highlighted_in_regex_mode(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/dir"), json!({"one.rs": "const ONE: usize = 1;"}))
            .await;
        let project = Project::test(fs.clone(), [path!("/dir").as_ref()], cx).await;
        let language_registry = project.read_with(cx, |project, _| project.languages().clone());
        language_registry.add(Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "regex".into(),
                ..Default::default()
            },
            None,
        )));

        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let seed_query = workspace.update_in(cx, |workspace, window, cx| {
            let editor = cx.new(|cx| {
                let mut editor = Editor::multi_line(window, cx);
                editor.set_text("O.E(", window, cx);
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor
            });
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
            let mut seed_query = TextFinder::seed_query(workspace, window, cx);
            seed_query.options = Some(SearchOptions::REGEX);
            seed_query
        });
        workspace
            .update_in(cx, |_, window, cx| TextFinder::open(seed_query, window, cx))
            .await;
        cx.run_until_parked();

        let picker = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<TextFinder>(cx)
                .expect("text finder should be open")
                .read(cx)
                .picker
                .clone()
        });

        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "O\\.E\\(");
            assert_eq!(
                query_language_name(&picker.delegate, cx).as_deref(),
                Some("regex"),
                "query should be highlighted as a regex while the regex filter is on"
            );
        });

        picker.update_in(cx, |picker, window, cx| {
            toggle_search_option(picker, SearchOptions::REGEX, window, cx);
        });

        picker.read_with(cx, |picker, cx| {
            assert_eq!(
                query_language_name(&picker.delegate, cx),
                None,
                "highlighting should be dropped once the regex filter is off"
            );
        });
    }

    async fn open_text_finder(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<Delegate>> {
        workspace
            .update_in(cx, |workspace, window, cx| {
                let seed_query = TextFinder::seed_query(workspace, window, cx);
                TextFinder::open(seed_query, window, cx)
            })
            .await;
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<TextFinder>(cx)
                .expect("text finder should be open")
                .read(cx)
                .picker
                .clone()
        })
    }

    #[gpui::test]
    async fn test_search_option_keybindings(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            let jetbrains_keymap = settings::BaseKeymap::JetBrains
                .asset_path()
                .expect("JetBrains should have a base keymap");
            for (path, source) in [
                (
                    settings::DEFAULT_KEYMAP_PATH,
                    settings::KeybindSource::Default,
                ),
                (jetbrains_keymap, settings::KeybindSource::Base),
            ] {
                let mut bindings =
                    settings::KeymapFile::load_asset_allow_partial_failure(path, cx).unwrap();
                for binding in &mut bindings {
                    binding.set_meta(source.meta());
                }
                cx.bind_keys(bindings);
            }
        });

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/dir"),
            json!({"one.rs": "const ONE: usize = 1; // one"}),
        )
        .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(language::Language::new(
                language::LanguageConfig {
                    name: "regex".into(),
                    ..Default::default()
                },
                None,
            )))
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);

        let picker = open_text_finder(&workspace, cx).await;
        cx.simulate_input("one");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| assert_eq!(picker.delegate.matches.len(), 2));

        cx.update(|window, cx| {
            let focus_handle = picker.read(cx).delegate.focus_handle.clone();
            for action in [
                &ToggleCaseSensitive as &dyn gpui::Action,
                &crate::ToggleWholeWord,
                &crate::ToggleRegex,
                &crate::ToggleIncludeIgnored,
            ] {
                assert!(
                    window
                        .highest_precedence_binding_for_action_in(action, &focus_handle)
                        .is_some(),
                    "{} should show a key in its tooltip",
                    action.name()
                );
            }
        });

        let keystrokes: &[(&str, SearchOptions)] = if cfg!(target_os = "macos") {
            &[
                ("alt-cmd-c", SearchOptions::CASE_SENSITIVE),
                ("alt-cmd-w", SearchOptions::WHOLE_WORD),
                ("alt-cmd-x", SearchOptions::REGEX),
                ("cmd-shift-i", SearchOptions::INCLUDE_IGNORED),
                ("alt-c", SearchOptions::CASE_SENSITIVE),
                ("alt-w", SearchOptions::WHOLE_WORD),
                ("alt-x", SearchOptions::REGEX),
                ("ctrl-alt-c", SearchOptions::CASE_SENSITIVE),
                ("ctrl-alt-w", SearchOptions::WHOLE_WORD),
                ("ctrl-alt-x", SearchOptions::REGEX),
            ]
        } else {
            &[
                ("alt-c", SearchOptions::CASE_SENSITIVE),
                ("alt-w", SearchOptions::WHOLE_WORD),
                ("alt-r", SearchOptions::REGEX),
                ("ctrl-shift-i", SearchOptions::INCLUDE_IGNORED),
                ("alt-x", SearchOptions::REGEX),
            ]
        };
        for &(keystroke, option) in keystrokes {
            cx.simulate_keystrokes(keystroke);
            picker.read_with(cx, |picker, cx| {
                assert!(
                    picker.delegate.search_options.contains(option),
                    "{keystroke} should turn on {option:?}"
                );
                assert_eq!(
                    query_language_name(&picker.delegate, cx).is_some(),
                    option == SearchOptions::REGEX,
                    "{keystroke} should only highlight the query in regex mode"
                );
            });
            if option == SearchOptions::CASE_SENSITIVE {
                cx.executor()
                    .advance_clock(std::time::Duration::from_millis(150));
                cx.run_until_parked();
                picker.read_with(cx, |picker, _| assert_eq!(picker.delegate.matches.len(), 1));
            }

            cx.simulate_keystrokes(keystroke);
            picker.read_with(cx, |picker, _| {
                assert!(
                    !picker.delegate.search_options.contains(option),
                    "{keystroke} should turn off {option:?}"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_search_options_restored_on_reopen(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/dir"), json!({"one.rs": "const ONE: usize = 1;"}))
            .await;
        let project = Project::test(fs, [path!("/dir").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        workspace.update(cx, |workspace, _cx| {
            workspace.set_random_database_id();
        });
        let persistence_task = workspace.update_in(cx, |workspace, window, cx| {
            workspace.flush_serialization(window, cx)
        });
        persistence_task.await;

        let restored_options = SearchOptions::CASE_SENSITIVE | SearchOptions::REGEX;
        let picker = open_text_finder(&workspace, cx).await;
        cx.dispatch_action(ToggleCaseSensitive);
        cx.dispatch_action(crate::ToggleRegex);
        cx.simulate_input("ONE");
        picker.update_in(cx, |picker, window, cx| picker.set_query("", window, cx));
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();

        let picker = open_text_finder(&workspace, cx).await;
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "");
            assert_eq!(picker.delegate.search_options, restored_options);
        });
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let editor = cx.new(|cx| {
                let mut editor = Editor::multi_line(window, cx);
                editor.set_text("O.E(", window, cx);
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor
            });
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });
        let picker = open_text_finder(&workspace, cx).await;
        picker.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "O\\.E\\(");
            assert_eq!(picker.delegate.search_options, restored_options);
        });
    }

    fn query_language_name(delegate: &Delegate, cx: &App) -> Option<String> {
        let query_buffer = delegate
            .query_editor
            .as_ref()?
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()?;
        Some(query_buffer.read(cx).language()?.name().to_string())
    }
}
