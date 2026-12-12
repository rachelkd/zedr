//! Stages or unstages the file under the cursor, like gitsigns'
//! `stage_buffer` and `reset_buffer_index`.
use editor::Editor;
use git::repository::RepoPath;
use gpui::{Action, App, Context, Entity};
use project::{ProjectItem as _, git_store::Repository};
use workspace::{Workspace, notifications::NotifyTaskExt as _};

/// Handles `git::StageFile` and `git::UnstageFile` in editors with a project.
/// The git panel's commit message editor has none, so the panel still handles
/// them for its selected entries when that editor is focused.
pub(crate) fn register(editor: &mut Editor, cx: &mut Context<Editor>) {
    if editor.project().is_none() {
        return;
    }
    register_file_action::<git::StageFile>(editor, true, cx);
    register_file_action::<git::UnstageFile>(editor, false, cx);
}

fn register_file_action<A: Action>(editor: &mut Editor, stage: bool, cx: &mut Context<Editor>) {
    let editor_handle = cx.weak_entity();
    editor
        .register_action(move |_: &A, window, cx| {
            let Ok(Some((workspace, repository, repo_path))) =
                editor_handle.read_with(cx, cursor_file)
            else {
                return;
            };
            let task = repository.update(cx, |repository, cx| {
                if stage {
                    repository.stage_entries(vec![repo_path], cx)
                } else {
                    repository.unstage_entries(vec![repo_path], cx)
                }
            });
            task.detach_and_notify_err(workspace.downgrade(), window, cx);
        })
        .detach();
}

/// Finds the repository path of the file under the cursor. Commit and blame
/// views show historic versions, which have no project path.
fn cursor_file(
    editor: &Editor,
    cx: &App,
) -> Option<(Entity<Workspace>, Entity<Repository>, RepoPath)> {
    let project = editor.project()?.read(cx);
    let multibuffer = editor.buffer().read(cx);
    let snapshot = multibuffer.snapshot(cx);
    let (anchor, _) = snapshot.anchor_to_buffer_anchor(editor.selections.newest_anchor().head())?;
    // The left side of a split diff shows the base text, whose diff names the
    // file's buffer.
    let buffer_id = snapshot
        .diff_for_buffer_id(anchor.buffer_id)
        .map_or(anchor.buffer_id, |diff| diff.buffer_id());
    let buffer = multibuffer
        .buffer(buffer_id)
        .or_else(|| project.buffer_for_id(buffer_id, cx))?;
    let project_path = buffer.read(cx).project_path(cx)?;
    let (repository, repo_path) = project
        .git_store()
        .read(cx)
        .repository_and_path_for_project_path(&project_path, cx)?;
    Some((editor.workspace()?, repository, repo_path))
}

#[cfg(test)]
mod tests {
    use crate::{
        git_panel::{FocusEditor, GitPanel},
        matching_cursor::tests::add_commit_editor,
        project_diff::{Diff, ProjectDiff},
    };
    use editor::SplittableEditor;
    use editor::{Editor, MultiBufferOffset};
    use fs::Fs as _;
    use git::repository::RepoPath;
    use gpui::{
        Action, Entity, Focusable as _, TestAppContext, VisualContext as _, VisualTestContext,
    };
    use language::Point;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{DiffViewStyle, SettingsStore};
    use std::{path::Path, sync::Arc, time::Duration};
    use util::{path, rel_path::rel_path};
    use workspace::{MultiWorkspace, Workspace};

    fn dot_git() -> &'static Path {
        Path::new(path!("/project/.git"))
    }

    async fn open_project<'a>(
        tree: serde_json::Value,
        head: &[(&str, String)],
        index: &[(&str, String)],
        cx: &'a mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<Workspace>, &'a mut VisualTestContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), tree).await;
        fs.set_head_for_repo(dot_git(), head, "head");
        fs.set_index_for_repo(dot_git(), index);
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        (fs, workspace, cx)
    }

    async fn open_editor(
        file_name: &str,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Editor> {
        let worktree_id = workspace.read_with(cx, |workspace, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next();
            worktree.expect("project has a worktree").read(cx).id()
        });
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path(file_name)), None, true, window, cx)
            })
            .await
            .expect("file should open")
            .downcast::<Editor>()
            .expect("file should open in an editor");
        cx.run_until_parked();
        editor
    }

    fn index_text(fs: &FakeFs, file_name: &str) -> Option<String> {
        let path = RepoPath::new(file_name).expect("valid repository path");
        fs.with_git_state(dot_git(), false, |state| {
            state
                .index_contents
                .get(&path)
                .map(|text| String::from_utf8_lossy(text).into_owned())
        })
        .expect("repository should exist")
    }

    fn lines(count: u32) -> String {
        (0..count).map(|row| format!("line {row}\n")).collect()
    }

    #[gpui::test]
    async fn test_stage_file_stages_every_change_in_the_file(cx: &mut TestAppContext) {
        let head = lines(30);
        let index = head.replace("line 2\n", "staged 2\n");
        let on_disk = index.replace("line 15\n", "unstaged 15\n");
        let (fs, workspace, cx) = open_project(
            json!({ ".git": {}, "file.txt": on_disk.clone() }),
            &[("file.txt", head)],
            &[("file.txt", index)],
            cx,
        )
        .await;
        let editor = open_editor("file.txt", &workspace, cx).await;
        editor.update(cx, |editor, cx| {
            editor.edit([(Point::new(25, 0)..Point::new(25, 4), "unsaved")], cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(git::StageFile);
        cx.run_until_parked();
        let staged = on_disk.replace("line 25\n", "unsaved 25\n");
        let saved = fs
            .load(path!("/project/file.txt").as_ref())
            .await
            .expect("file should exist");
        assert_eq!(saved, staged);
        assert_eq!(index_text(&fs, "file.txt"), Some(staged.clone()));

        // Staging again keeps everything staged instead of toggling.
        cx.dispatch_action(git::StageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "file.txt"), Some(staged));
        assert_no_notifications(&workspace, cx);
    }

    #[gpui::test]
    async fn test_stage_file_adds_an_untracked_file_and_unstage_file_removes_it(
        cx: &mut TestAppContext,
    ) {
        let tracked = [("tracked.txt", "tracked\n".to_string())];
        let (fs, workspace, cx) = open_project(
            json!({ ".git": {}, "tracked.txt": "tracked\n", "new.txt": "new\n" }),
            &tracked,
            &tracked,
            cx,
        )
        .await;
        open_editor("new.txt", &workspace, cx).await;

        cx.dispatch_action(git::StageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "new.txt"), Some("new\n".into()));

        cx.dispatch_action(git::UnstageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "new.txt"), None);
    }

    #[gpui::test]
    async fn test_stage_file_in_project_diff_stages_only_the_cursor_file(cx: &mut TestAppContext) {
        let head = [
            ("a.txt", "old a\n".to_string()),
            ("b.txt", "old b\n".to_string()),
        ];
        let (fs, workspace, cx) = open_project(
            json!({ ".git": {}, "a.txt": "new a\n", "b.txt": "new b\n" }),
            &head,
            &head,
            cx,
        )
        .await;
        let diff_editor = open_project_diff(&workspace, cx);
        diff_editor.update_in(cx, |editor, window, cx| editor.split(window, cx));
        cx.run_until_parked();
        let (lhs_editor, rhs_editor) = diff_editor.read_with(cx, |editor, _| {
            let lhs_editor = editor.lhs_editor().expect("diff should be split");
            (lhs_editor.clone(), editor.rhs_editor().clone())
        });

        run_at(&lhs_editor, "old a", git::StageFile, cx);
        assert_eq!(index_text(&fs, "a.txt"), Some("new a\n".into()));
        assert_eq!(index_text(&fs, "b.txt"), Some("old b\n".into()));

        run_at(&rhs_editor, "new b", git::StageFile, cx);
        assert_eq!(index_text(&fs, "b.txt"), Some("new b\n".into()));
    }

    #[gpui::test]
    async fn test_unstage_file_unstages_every_staged_change_in_the_file(cx: &mut TestAppContext) {
        let head = lines(30);
        let index = head.replace("line 2\n", "staged 2\n");
        let on_disk = index.replace("line 15\n", "unstaged 15\n");
        let (fs, workspace, cx) = open_project(
            json!({ ".git": {}, "file.txt": on_disk.clone() }),
            &[("file.txt", head.clone())],
            &[("file.txt", index)],
            cx,
        )
        .await;
        open_editor("file.txt", &workspace, cx).await;

        cx.dispatch_action(git::UnstageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "file.txt"), Some(head.clone()));
        let on_disk_after = fs
            .load(path!("/project/file.txt").as_ref())
            .await
            .expect("file should exist");
        assert_eq!(on_disk_after, on_disk);

        // Unstaging again keeps everything unstaged instead of toggling.
        cx.dispatch_action(git::UnstageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "file.txt"), Some(head));
        assert_no_notifications(&workspace, cx);
    }

    #[gpui::test]
    async fn test_unstage_file_in_project_diff_returns_an_added_file_to_untracked(
        cx: &mut TestAppContext,
    ) {
        let index = [
            ("a.txt", "added a\n".to_string()),
            ("b.txt", "added b\n".to_string()),
        ];
        let (fs, workspace, cx) = open_project(
            json!({ ".git": {}, "a.txt": "added a\n", "b.txt": "added b\n" }),
            &[],
            &index,
            cx,
        )
        .await;
        let diff_editor = open_project_diff(&workspace, cx);
        let rhs_editor = diff_editor.read_with(cx, |editor, _| editor.rhs_editor().clone());

        run_at(&rhs_editor, "added a", git::UnstageFile, cx);
        assert_eq!(index_text(&fs, "a.txt"), None);
        assert_eq!(index_text(&fs, "b.txt"), Some("added b\n".into()));
    }

    #[gpui::test]
    async fn test_file_staging_does_nothing_in_a_commit_view(cx: &mut TestAppContext) {
        let head = [("file.txt", "old\n".to_string())];
        let (fs, workspace, cx) =
            open_project(json!({ ".git": {}, "file.txt": "new\n" }), &head, &head, cx).await;
        let commit_editor = add_commit_editor(
            "old\n",
            "new\n".into(),
            DiffViewStyle::Split,
            &workspace,
            cx,
        )
        .await;
        let (lhs_editor, rhs_editor) = commit_editor.read_with(cx, |editor, _| {
            let lhs_editor = editor.lhs_editor().expect("commit view should be split");
            (lhs_editor.clone(), editor.rhs_editor().clone())
        });

        run_at(&lhs_editor, "old", git::StageFile, cx);
        run_at(&rhs_editor, "new", git::StageFile, cx);
        assert_eq!(index_text(&fs, "file.txt"), Some("old\n".into()));

        fs.set_index_for_repo(dot_git(), &[("file.txt", "new\n".to_string())]);
        cx.run_until_parked();
        run_at(&lhs_editor, "old", git::UnstageFile, cx);
        run_at(&rhs_editor, "new", git::UnstageFile, cx);
        assert_eq!(index_text(&fs, "file.txt"), Some("new\n".into()));
        assert_no_notifications(&workspace, cx);
    }

    fn assert_no_notifications(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        let notifications = workspace.read_with(cx, |workspace, _| workspace.notification_ids());
        assert!(
            notifications.is_empty(),
            "unexpected notifications: {notifications:?}"
        );
    }

    fn open_project_diff(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SplittableEditor> {
        cx.focus(workspace);
        cx.dispatch_action(Diff);
        cx.run_until_parked();
        workspace.update(cx, |workspace, cx| {
            let project_diff = workspace.active_item_as::<ProjectDiff>(cx);
            project_diff
                .expect("project diff should open")
                .read(cx)
                .editor(cx)
        })
    }

    fn run_at(
        editor: &Entity<Editor>,
        text: &str,
        action: impl Action,
        cx: &mut VisualTestContext,
    ) {
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let offset = snapshot
                .text()
                .find(text)
                .expect("text should be in the diff");
            let offset = MultiBufferOffset(offset);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([offset..offset])
            });
            window.focus(&editor.focus_handle(cx), cx);
        });
        cx.dispatch_action(action);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_git_panel_handles_file_staging_from_the_commit_editor(cx: &mut TestAppContext) {
        let head = [("file.txt", "old\n".to_string())];
        let (fs, workspace, cx) =
            open_project(json!({ ".git": {}, "file.txt": "new\n" }), &head, &head, cx).await;
        let panel = workspace.update_in(cx, GitPanel::new_test);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<GitPanel>(window, cx);
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(FocusEditor);
        cx.run_until_parked();
        let commit_editor_focused = cx.update(|window, cx| {
            let panel_focus = panel.focus_handle(cx);
            !panel_focus.is_focused(window) && panel_focus.contains_focused(window, cx)
        });
        assert!(commit_editor_focused);

        cx.dispatch_action(git::StageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "file.txt"), Some("new\n".into()));

        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.dispatch_action(git::UnstageFile);
        cx.run_until_parked();
        assert_eq!(index_text(&fs, "file.txt"), Some("old\n".into()));
    }
}
