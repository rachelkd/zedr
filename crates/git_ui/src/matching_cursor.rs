//! Opens git views at the line under the source editor's cursor, at the same
//! height on screen.
use buffer_diff::BufferDiff;
use editor::{
    Editor, RowInfo, SelectionEffects, SplittableEditor, display_map::ToDisplayPoint as _,
    scroll::Autoscroll,
};
use git::{Oid, blame::BlameEntry, repository::RepoPath};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, Global, TaskExt as _, WeakEntity, Window,
};
use language::{Anchor, Bias, BufferSnapshot, Point, TextBufferSnapshot, ToPoint as _};
use project::{ProjectPath, git_store::Repository};
use std::sync::Arc;
use util::ResultExt as _;
use workspace::Workspace;

/// Returns the editor's cursor as a buffer anchor, with the autoscroll that
/// puts a cursor at the same height on screen.
pub(crate) fn cursor(
    editor: &mut Editor,
    cx: &mut Context<Editor>,
) -> Option<(Anchor, Autoscroll)> {
    let head = editor.selections.newest_anchor().head();
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let (anchor, _) = snapshot.anchor_to_buffer_anchor(head)?;
    Some((anchor, same_height(editor.cursor_top_offset(cx))))
}

fn same_height(top_offset: Option<f64>) -> Autoscroll {
    top_offset.map_or_else(Autoscroll::center, Autoscroll::top_relative)
}

/// Maps `point` in `old_text` to the matching point in `new`. A point in a
/// changed region maps to the start of what replaced it.
pub(crate) async fn map_point(
    old_text: Arc<str>,
    point: Point,
    new: &TextBufferSnapshot,
    cx: &mut AsyncApp,
) -> Point {
    let diff = cx.new(|cx| BufferDiff::new(new, None, None, cx));
    diff.update(cx, |diff, cx| {
        diff.set_base_text(Some(old_text), new.clone(), cx)
    })
    .await;
    diff.read_with(cx, |diff, cx| {
        diff.snapshot(cx)
            .base_text_point_to_buffer_point(point, new)
    })
}

/// Moves the editor's cursor to `point` in `buffer`, clamped to the buffer,
/// if the editor shows that point.
pub(crate) fn move_cursor(
    editor: &mut Editor,
    buffer: &TextBufferSnapshot,
    point: Point,
    autoscroll: Autoscroll,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let anchor = buffer.anchor_before(buffer.clip_point(point, Bias::Left));
    let Some(anchor) = editor
        .buffer()
        .read(cx)
        .snapshot(cx)
        .anchor_in_excerpt(anchor)
    else {
        return;
    };
    editor.change_selections(
        SelectionEffects::scroll(autoscroll).unfold(),
        window,
        cx,
        |selections| selections.select_anchor_ranges([anchor..anchor]),
    );
}

/// Opens the working copy of the file under the commit view's cursor, with the
/// cursor on the matching line. Returns false if the cursor isn't in a file.
pub(crate) fn open_file_at_head(
    commit_editor: &Entity<SplittableEditor>,
    repository: &Entity<Repository>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some((buffer, point, autoscroll)) = commit_cursor(commit_editor, cx) else {
        return false;
    };
    let Some(file) = buffer.file() else {
        return false;
    };
    let workspace = commit_editor.read(cx).rhs_editor().read(cx).workspace();
    let Some(workspace) = workspace else {
        return false;
    };
    let project_path = repository
        .read(cx)
        .repo_path_to_project_path(&RepoPath::from_rel_path(file.path()), cx)
        .unwrap_or(ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: file.path().clone(),
        });
    let open = workspace.update(cx, |workspace, cx| {
        workspace.open_path_preview(project_path, None, false, false, true, window, cx)
    });
    let commit_text = Arc::from(buffer.text());
    window
        .spawn(cx, async move |cx| {
            let Some(editor) = open.await?.downcast::<Editor>() else {
                return Ok(());
            };
            let buffer = editor.read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton());
            let Some(buffer) = buffer else {
                return Ok(());
            };
            let working_copy = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let point = map_point(commit_text, point, &working_copy, cx).await;
            editor.update_in(cx, |editor, window, cx| {
                move_cursor(editor, &working_copy, point, autoscroll, window, cx)
            })
        })
        .detach_and_log_err(cx);
    true
}

/// Returns the commit's version of the file under the commit view's cursor,
/// with the cursor's position in it.
fn commit_cursor(
    commit_editor: &Entity<SplittableEditor>,
    cx: &mut App,
) -> Option<(BufferSnapshot, Point, Autoscroll)> {
    let commit_editor = commit_editor.read(cx);
    let editor = commit_editor.focused_editor().clone();
    let rhs_editor = commit_editor.rhs_editor().clone();
    let (anchor, autoscroll) = editor.update(cx, cursor)?;
    let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
    let buffer = snapshot.buffer_for_id(anchor.buffer_id)?;
    let point = anchor.to_point(buffer);
    if editor == rhs_editor {
        return Some((buffer.clone(), point, autoscroll));
    }
    // The left side of a split view shows the parent's version of the file in
    // a buffer with no file.
    let diff = snapshot.diff_for_buffer_id(anchor.buffer_id)?;
    let rhs_buffer = rhs_editor
        .read(cx)
        .buffer()
        .read(cx)
        .buffer(diff.buffer_id())?
        .read(cx)
        .snapshot();
    let point = diff.base_text_point_to_buffer_point(point, &rhs_buffer);
    Some((rhs_buffer, point, autoscroll))
}

/// The editor that a blame commit or revision is being opened from.
#[derive(Default)]
struct BlameSource(Option<WeakEntity<Editor>>);

impl Global for BlameSource {}

/// Remembers the workspace's active editor, so that a commit or revision
/// opened from its blame can put the cursor on the blamed line. Doesn't read
/// the editor, which may be the one running the blame action.
pub(crate) fn remember_blame_source(workspace: &WeakEntity<Workspace>, cx: &mut App) {
    let editor = workspace
        .upgrade()
        .and_then(|workspace| workspace.read(cx).active_item(cx))
        .and_then(|item| item.downcast::<Editor>());
    cx.default_global::<BlameSource>().0 = editor.map(|editor| editor.downgrade());
}

/// Takes the remembered blame source and returns the blame entry under its
/// cursor, with the cursor's position in the entry's commit.
fn take_blame_line(cx: &mut App) -> Option<(BlameEntry, Point, Autoscroll)> {
    let editor = cx.default_global::<BlameSource>().0.take()?.upgrade()?;
    editor.update(cx, |editor, cx| {
        let display_snapshot = editor.display_snapshot(cx);
        let selection = editor.selections.newest::<Point>(&display_snapshot);
        let head = selection.head();
        // Clicking the blame gutter selects the clicked line through the start
        // of the next line.
        let cursor = if !selection.reversed && head.column == 0 && selection.start.row < head.row {
            selection.start
        } else {
            head
        };
        let rows_below_cursor = head.to_display_point(&display_snapshot).row().0
            - cursor.to_display_point(&display_snapshot).row().0;

        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let (buffer, point) = snapshot.point_to_buffer_point(cursor)?;
        let row = RowInfo {
            buffer_id: Some(buffer.remote_id()),
            buffer_row: Some(point.row),
            ..Default::default()
        };
        let entry = editor
            .blame()?
            .update(cx, |blame, cx| blame.blame_for_rows(&[row], cx).next())
            .flatten()
            .map(|(_, entry)| entry)?;

        let row = entry.original_line_number.saturating_sub(1)
            + point.row.saturating_sub(entry.range.start);
        let top_offset = editor
            .cursor_top_offset(cx)
            .map(|offset| offset - rows_below_cursor as f64)
            .filter(|offset| *offset >= 0.);
        Some((
            entry,
            Point::new(row, point.column),
            same_height(top_offset),
        ))
    })
}

/// Puts the commit view's cursor on the blamed line, if the commit was opened
/// from a blame entry.
pub(crate) fn reveal_blame_line(
    commit_sha: &str,
    commit_editor: &Entity<SplittableEditor>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((entry, point, autoscroll)) = take_blame_line(cx) else {
        return;
    };
    if entry.sha.to_string() != commit_sha {
        return;
    }
    let Some(path) = RepoPath::new(&entry.filename).log_err() else {
        return;
    };
    let editor = commit_editor.read(cx).rhs_editor().clone();
    let buffer = editor
        .read(cx)
        .buffer()
        .read(cx)
        .all_buffers_iter()
        .find(|buffer| {
            buffer
                .read(cx)
                .file()
                .is_some_and(|file| **file.path() == *path)
        });
    let Some(buffer) = buffer else {
        return;
    };
    let buffer = buffer.read(cx).text_snapshot();
    editor.update(cx, |editor, cx| {
        move_cursor(editor, &buffer, point, autoscroll, window, cx)
    });
}

/// Puts the cursor of the editor that blames `revision` on the blamed line,
/// if it was opened from a blame entry.
pub(crate) fn go_to_blame_line(
    revision: Oid,
    editor: &Entity<Editor>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((entry, point, autoscroll)) = take_blame_line(cx) else {
        return;
    };
    // The parent's version of the file isn't loaded, so the line keeps its
    // number from the blamed commit.
    let previous = entry.previous_sha_and_filename().map(|(sha, _)| sha);
    if revision != entry.sha && Some(revision) != previous {
        return;
    }
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let buffer = buffer.read(cx).text_snapshot();
    editor.update(cx, |editor, cx| {
        move_cursor(editor, &buffer, point, autoscroll, window, cx)
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::commit_view::{GitBlob, build_buffer};
    use editor::{
        MultiBuffer, MultiBufferOffset, PathKey,
        actions::{BlamePreviousRevision, BlameRevision, OpenGitBlameCommit},
    };
    use git::blame::Blame;
    use gpui::{Focusable as _, TestAppContext, VisualTestContext};
    use language::Capability;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{DiffViewStyle, SettingsStore};
    use std::{ops::Range, path::Path};
    use util::{path, rel_path::rel_path};
    use workspace::{ItemHandle, MultiWorkspace};

    const COMMIT: &str = "1111111111111111111111111111111111111111";
    const PARENT: &str = "2222222222222222222222222222222222222222";
    const OTHER: &str = "3333333333333333333333333333333333333333";

    async fn open_project(
        file_text: String,
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<Workspace>,
        Entity<Repository>,
        &mut VisualTestContext,
    ) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "file.txt": file_text }),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());
        (fs, workspace, repository, cx)
    }

    /// Adds a commit view's editor showing `file.txt` change from `old_text`
    /// to `new_text`.
    pub(crate) async fn add_commit_editor(
        old_text: &str,
        new_text: String,
        style: DiffViewStyle,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SplittableEditor> {
        let (worktree_id, languages) = workspace.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            let worktree = project
                .worktrees(cx)
                .next()
                .expect("project has a worktree");
            (worktree.read(cx).id(), project.languages().clone())
        });
        let file = Arc::new(GitBlob {
            path: RepoPath::new("file.txt").expect("valid repository path"),
            worktree_id,
            is_deleted: false,
            is_binary: false,
            display_name: "file.txt".into(),
        }) as Arc<dyn language::File>;
        let buffer = cx
            .update(|window, cx| {
                window.spawn(cx, async move |cx| {
                    build_buffer(new_text, file, &languages, cx).await
                })
            })
            .await
            .expect("commit buffer should build");
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
        let diff = cx.new(|cx| BufferDiff::new(&snapshot, None, None, cx));
        diff.update(cx, |diff, cx| {
            diff.set_base_text(Some(old_text.into()), snapshot.clone(), cx)
        })
        .await;

        let commit_editor = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let multibuffer = cx.new(|cx| {
                let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
                multibuffer.set_all_diff_hunks_expanded(cx);
                multibuffer
            });
            let commit_editor = cx.new(|cx| {
                let mut editor = SplittableEditor::new(
                    style,
                    multibuffer,
                    project,
                    workspace_entity,
                    window,
                    cx,
                );
                editor.update_excerpts_for_path(
                    PathKey::with_sort_prefix(0, rel_path("file.txt").into()),
                    buffer,
                    [Point::zero()..snapshot.max_point()],
                    3,
                    diff,
                    cx,
                );
                editor
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_editor.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_editor
        });
        if style == DiffViewStyle::Split {
            commit_editor.update_in(cx, |editor, window, cx| editor.split(window, cx));
        }
        cx.run_until_parked();
        commit_editor
    }

    /// Activates `item`, focuses its `editor` and puts the cursor `column`
    /// characters into the line that starts with `line_start`. Returns the
    /// cursor's height on screen.
    fn place_cursor(
        workspace: &Entity<Workspace>,
        item: &dyn ItemHandle,
        editor: &Entity<Editor>,
        line_start: &str,
        column: u32,
        cx: &mut VisualTestContext,
    ) -> Option<f64> {
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(item, true, true, window, cx);
        });
        editor.update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let offset = format!("\n{}", snapshot.text())
                .find(&format!("\n{line_start}"))
                .expect("the editor should show the line");
            let point = snapshot.offset_to_point(MultiBufferOffset(offset)) + Point::new(0, column);
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([point..point]);
            });
        });
        cx.run_until_parked();
        top_offset(editor, cx)
    }

    fn active_editor(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<Editor> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("an editor should be active")
        })
    }

    /// Returns the cursor's position in its buffer.
    fn cursor_point(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Option<Point> {
        editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let head = editor.selections.newest::<Point>(&snapshot).head();
            let (_, point) = snapshot.buffer_snapshot().point_to_buffer_point(head)?;
            Some(point)
        })
    }

    fn top_offset(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> Option<f64> {
        editor.update(cx, |editor, cx| editor.cursor_top_offset(cx))
    }

    fn lines(prefix: &str, count: u32) -> String {
        (0..count).map(|row| format!("{prefix} {row}\n")).collect()
    }

    fn open_file_at_head_from(
        workspace: &Entity<Workspace>,
        repository: &Entity<Repository>,
        commit_editor: &Entity<SplittableEditor>,
        editor: &Entity<Editor>,
        line_start: &str,
        column: u32,
        cx: &mut VisualTestContext,
    ) -> (Entity<Editor>, Option<f64>) {
        let commit_top_offset =
            place_cursor(workspace, commit_editor, editor, line_start, column, cx);
        cx.update(|window, cx| {
            assert!(open_file_at_head(commit_editor, repository, window, cx));
        });
        cx.run_until_parked();
        (active_editor(workspace, cx), commit_top_offset)
    }

    #[gpui::test]
    async fn test_open_file_at_head_follows_lines_inserted_after_commit(cx: &mut TestAppContext) {
        let new_text = lines("line", 40);
        let old_text = new_text.replace("line 10\n", "old 10\n");
        let working_copy = format!("inserted 0\ninserted 1\ninserted 2\n{new_text}");
        let (_, workspace, repository, cx) = open_project(working_copy, cx).await;
        let commit_editor =
            add_commit_editor(&old_text, new_text, DiffViewStyle::Unified, &workspace, cx).await;
        let rhs_editor = commit_editor.read_with(cx, |editor, _| editor.rhs_editor().clone());

        let (file_editor, commit_top_offset) = open_file_at_head_from(
            &workspace,
            &repository,
            &commit_editor,
            &rhs_editor,
            "line 12",
            3,
            cx,
        );
        assert_eq!(cursor_point(&file_editor, cx), Some(Point::new(15, 3)));
        assert!(commit_top_offset.is_some());
        assert_eq!(top_offset(&file_editor, cx), commit_top_offset);

        // A deleted line goes to where the commit replaced it, in the same tab.
        let (reused_editor, _) = open_file_at_head_from(
            &workspace,
            &repository,
            &commit_editor,
            &rhs_editor,
            "old 10",
            2,
            cx,
        );
        assert_eq!(reused_editor, file_editor);
        assert_eq!(cursor_point(&file_editor, cx), Some(Point::new(13, 0)));
    }

    #[gpui::test]
    async fn test_open_file_at_head_from_left_side(cx: &mut TestAppContext) {
        let new_text = lines("line", 40);
        let old_text = new_text.replace("line 10\n", "removed\nline 10\n");
        let working_copy = format!("inserted 0\ninserted 1\n{new_text}");
        let (_, workspace, repository, cx) = open_project(working_copy, cx).await;
        let commit_editor =
            add_commit_editor(&old_text, new_text, DiffViewStyle::Split, &workspace, cx).await;
        let lhs_editor = commit_editor.read_with(cx, |editor, _| {
            editor
                .lhs_editor()
                .expect("the commit editor should be split")
                .clone()
        });

        // The commit deleted the line above `line 10`, so the cursor goes to
        // where `line 10` is now.
        let (file_editor, _) = open_file_at_head_from(
            &workspace,
            &repository,
            &commit_editor,
            &lhs_editor,
            "removed",
            2,
            cx,
        );
        assert_eq!(cursor_point(&file_editor, cx), Some(Point::new(12, 0)));

        let (reused_editor, _) = open_file_at_head_from(
            &workspace,
            &repository,
            &commit_editor,
            &lhs_editor,
            "line 12",
            3,
            cx,
        );
        assert_eq!(reused_editor, file_editor);
        assert_eq!(cursor_point(&file_editor, cx), Some(Point::new(14, 3)));
    }

    fn blame_entry(sha: &str, range: Range<u32>, original_line_number: u32) -> BlameEntry {
        BlameEntry {
            sha: sha.parse().expect("valid sha"),
            range,
            original_line_number,
            author: None,
            author_mail: None,
            author_time: None,
            author_tz: None,
            committer_name: None,
            committer_email: None,
            committer_time: None,
            committer_tz: None,
            summary: None,
            previous: Some(format!("{PARENT} file.txt")),
            filename: "file.txt".into(),
            boundary: false,
        }
    }

    /// Opens `file.txt` with blame where `COMMIT` added rows 10 to 19, which
    /// were rows 19 to 28 in that commit.
    async fn open_blamed_file(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<Workspace>,
        Entity<Editor>,
        &mut VisualTestContext,
    ) {
        let (fs, workspace, _, cx) = open_project(lines("line", 40), cx).await;
        let blame = Blame {
            entries: vec![
                blame_entry(OTHER, 0..10, 1),
                blame_entry(COMMIT, 10..20, 20),
                blame_entry(OTHER, 20..40, 11),
            ],
            ..Default::default()
        };
        fs.set_blame_for_repo(
            Path::new(path!("/project/.git")),
            vec![(RepoPath::new("file.txt").expect("valid path"), blame)],
        );
        let worktree_id = workspace.read_with(cx, |workspace, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next();
            worktree.expect("project has a worktree").read(cx).id()
        });
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path("file.txt")), None, true, window, cx)
            })
            .await
            .expect("file should open")
            .downcast::<Editor>()
            .expect("file should open in an editor");
        editor.update_in(cx, |editor, window, cx| {
            editor.toggle_git_blame(&git::Blame {}, window, cx);
        });
        cx.run_until_parked();
        (fs, workspace, editor, cx)
    }

    /// Makes `revision` the repository's HEAD, with `text` as its `file.txt`.
    fn add_revision(fs: &FakeFs, revision: &str, text: String) {
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_for_repo(dot_git, &[("file.txt", text)], revision);
        let path = RepoPath::new("file.txt").expect("valid path");
        let revision = revision.parse().expect("valid sha");
        fs.with_git_state(dot_git, true, |state| {
            state
                .blames_at_revision
                .insert((path, revision), Blame::default());
        })
        .expect("repository should exist");
    }

    #[gpui::test]
    async fn test_open_blame_commit_at_blamed_line(cx: &mut TestAppContext) {
        let (_, workspace, editor, cx) = open_blamed_file(cx).await;
        let source_top_offset = place_cursor(&workspace, &editor, &editor, "line 12", 3, cx);
        assert!(source_top_offset.is_some());
        cx.dispatch_action(OpenGitBlameCommit);
        cx.run_until_parked();

        // The fake repository loads no files, so show the commit's file the
        // way the commit view does once it loads.
        let commit_text = lines("commit", 60);
        let old_text = commit_text.replace(&lines("commit", 31), &lines("commit", 19));
        let commit_editor = add_commit_editor(
            &old_text,
            commit_text,
            DiffViewStyle::Unified,
            &workspace,
            cx,
        )
        .await;
        cx.update(|window, cx| reveal_blame_line(COMMIT, &commit_editor, window, cx));
        cx.run_until_parked();
        let rhs_editor = commit_editor.read_with(cx, |editor, _| editor.rhs_editor().clone());
        assert_eq!(cursor_point(&rhs_editor, cx), Some(Point::new(21, 3)));
        assert_eq!(top_offset(&rhs_editor, cx), source_top_offset);

        // Clicking the blame gutter selects the clicked line through the start
        // of the next line.
        let source_top_offset = place_cursor(&workspace, &editor, &editor, "line 13", 0, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_ranges([Point::new(13, 0)..Point::new(14, 0)]);
            });
        });
        cx.update(|_, cx| remember_blame_source(&workspace.downgrade(), cx));
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.activate_item(&commit_editor, true, true, window, cx);
        });
        cx.update(|window, cx| reveal_blame_line(COMMIT, &commit_editor, window, cx));
        cx.run_until_parked();
        assert_eq!(cursor_point(&rhs_editor, cx), Some(Point::new(22, 0)));
        assert_eq!(top_offset(&rhs_editor, cx), source_top_offset);
    }

    #[gpui::test]
    async fn test_blame_revision_at_blamed_line(cx: &mut TestAppContext) {
        let (fs, workspace, editor, cx) = open_blamed_file(cx).await;
        add_revision(&fs, COMMIT, lines("commit", 60));
        let source_top_offset = place_cursor(&workspace, &editor, &editor, "line 12", 3, cx);
        assert!(source_top_offset.is_some());
        cx.dispatch_action(BlameRevision);
        cx.run_until_parked();
        let revision_editor = active_editor(&workspace, cx);
        assert_ne!(revision_editor, editor);
        assert_eq!(cursor_point(&revision_editor, cx), Some(Point::new(21, 3)));
        assert_eq!(top_offset(&revision_editor, cx), source_top_offset);

        // The open revision's tab moves its cursor too.
        place_cursor(&workspace, &editor, &editor, "line 14", 1, cx);
        cx.dispatch_action(BlameRevision);
        cx.run_until_parked();
        assert_eq!(active_editor(&workspace, cx), revision_editor);
        assert_eq!(cursor_point(&revision_editor, cx), Some(Point::new(23, 1)));
    }

    #[gpui::test]
    async fn test_blame_previous_revision_keeps_commit_line_number(cx: &mut TestAppContext) {
        let (fs, workspace, editor, cx) = open_blamed_file(cx).await;
        add_revision(&fs, PARENT, lines("parent", 50));
        place_cursor(&workspace, &editor, &editor, "line 12", 3, cx);
        cx.dispatch_action(BlamePreviousRevision);
        cx.run_until_parked();
        let revision_editor = active_editor(&workspace, cx);
        assert_ne!(revision_editor, editor);
        assert_eq!(cursor_point(&revision_editor, cx), Some(Point::new(21, 3)));
    }
}
