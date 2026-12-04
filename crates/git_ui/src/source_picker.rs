//! Browse repository changes in the shared source picker.
use crate::commit_view::{CommitView, CommitViewOptions};

use editor::Editor;
use futures::future::join_all;
use git::{
    Oid,
    repository::{DiffType, LogSource, SearchCommitArgs},
};
use gpui::{App, Context, Entity, Focusable as _, Window, actions, prelude::*};
use language::{Buffer, Capability, Location, Point};
use picker::{PreviewSource, PreviewUpdate};
use picker_preview::SourceEntry;
use project::git_store::{CommitDataState, Repository};
use std::rc::Rc;
use workspace::Workspace;

actions!(
    git,
    [
        FindTrackedFiles,
        FindStatus,
        FindHunks,
        FindBranchChanges,
        FindCommits,
        FindFileCommits,
        FindLineCommits
    ]
);

pub(super) fn in_source_editor(workspace: &Workspace, window: &Window, cx: &App) -> bool {
    workspace
        .active_item(cx)
        .and_then(|item| item.downcast::<Editor>())
        .is_some_and(|editor| {
            editor.focus_handle(cx).contains_focused(window, cx)
                && editor.read(cx).buffer().read(cx).is_singleton()
        })
}

pub(super) fn register(workspace: &mut Workspace) {
    workspace
        .register_action(|w, _: &FindStatus, window, cx| changes(w, Changes::Files, window, cx));
    workspace
        .register_action(|w, _: &FindHunks, window, cx| changes(w, Changes::Hunks, window, cx));
    workspace.register_action(|w, _: &FindTrackedFiles, window, cx| {
        let project = w.project().clone();
        let Some(repo) = project.read(cx).active_repository(cx) else {
            return;
        };
        let root = repo.read(cx).work_directory_abs_path.to_path_buf();
        let command = project.update(cx, |project, cx| {
            project.exec_in_shell_at("git ls-files --cached -z".into(), Some(root.clone()), cx)
        });
        let files = cx.spawn(async move |_, _| {
            let output = command.await?.output().await?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|bytes| !bytes.is_empty())
                .filter_map(|bytes| {
                    let path = std::str::from_utf8(bytes).ok()?;
                    Some(SourceEntry::new(
                        path.to_owned(),
                        PreviewUpdate::from_path(root.join(path)),
                    ))
                })
                .collect())
        });
        picker_preview::browse_task(w, "Find a tracked file…", files, window, cx);
    });
    workspace.register_action(|w, _: &FindBranchChanges, window, cx| {
        changes(w, Changes::Branch, window, cx)
    });
    workspace.register_action(|w, _: &FindCommits, window, cx| {
        if let Some(repo) = w.project().read(cx).active_repository(cx) {
            history(w, repo, LogSource::Branch("HEAD".into()), None, window, cx);
        }
    });
    workspace
        .register_action(|w, _: &FindFileCommits, window, cx| file_history(w, false, window, cx));
    workspace
        .register_action(|w, _: &FindLineCommits, window, cx| file_history(w, true, window, cx));
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Changes {
    Files,
    Hunks,
    Branch,
}

pub(super) fn changes(
    workspace: &mut Workspace,
    kind: Changes,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(repo) = workspace.project().read(cx).active_repository(cx) else {
        return;
    };
    let task = cx.spawn(async move |_, cx| {
        let diffs = if kind == Changes::Branch {
            let base = repo
                .update(cx, |repo, _| repo.default_branch(true))
                .await??
                .ok_or_else(|| anyhow::anyhow!("No default branch for this repository"))?;
            vec![(DiffType::MergeBase { base_ref: base }, "")]
        } else {
            vec![
                (DiffType::HeadToWorktree, "unstaged"),
                (DiffType::HeadToIndex, "staged"),
            ]
        };
        let mut rows = Vec::new();
        let mut files = std::collections::HashSet::new();
        for (diff, stage) in diffs {
            let patch = repo.update(cx, |repo, cx| repo.diff(diff, cx)).await??;
            if patch.is_empty() {
                continue;
            }
            let positions = patch_locations(&patch, kind);
            cx.update(|cx| {
                let buffer = patch_buffer(patch, cx);
                let snapshot = buffer.read(cx).text_snapshot();
                for (row, label) in positions {
                    if kind == Changes::Files && !files.insert(label.clone()) {
                        continue;
                    }
                    let anchor = snapshot.anchor_before(Point::new(row, 0));
                    let label = if stage.is_empty() {
                        label
                    } else {
                        format!("{label}  ({stage})")
                    };
                    rows.push(SourceEntry::new(
                        label,
                        PreviewUpdate::from_location(
                            &Location {
                                buffer: buffer.clone(),
                                range: anchor..anchor,
                            },
                            cx,
                        ),
                    ));
                }
            });
        }
        if kind != Changes::Branch {
            repo.read_with(cx, |repo, _| {
                for entry in repo.status() {
                    let path = entry.repo_path.as_unix_str();
                    if entry.status.is_untracked()
                        || (kind == Changes::Files
                            && !files.contains(path)
                            && !entry.status.is_deleted())
                    {
                        let label = if entry.status.is_untracked() {
                            format!("{path}  (untracked)")
                        } else {
                            path.to_owned()
                        };
                        rows.push(SourceEntry::new(
                            label,
                            PreviewUpdate::from_path(repo.repo_path_to_abs_path(&entry.repo_path)),
                        ));
                    }
                }
            });
        }
        Ok(rows)
    });
    let title = match kind {
        Changes::Files => "Find a changed file…",
        Changes::Hunks => "Find a changed hunk…",
        Changes::Branch => "Find a branch change…",
    };
    picker_preview::browse_task(workspace, title, task, window, cx);
}

fn patch_locations(patch: &str, kind: Changes) -> Vec<(u32, String)> {
    let mut path = "";
    let mut header = None;
    let mut rows = Vec::new();
    for (index, line) in patch.lines().enumerate() {
        if let Some(file) = line.strip_prefix("diff --git ") {
            if let Some(row) = header.take() {
                rows.push((row, path.to_owned()));
            }
            path = file.split_once(" b/").map_or(file, |(_, new)| new);
            header = Some(index as u32);
        } else if kind == Changes::Hunks && line.starts_with("@@ ") {
            header = None;
            rows.push((index as u32, format!("{path}  {line}")));
        }
    }
    if let Some(row) = header {
        rows.push((row, path.to_owned()));
    }
    rows
}

fn patch_buffer(patch: String, cx: &mut App) -> Entity<Buffer> {
    cx.new(|cx| {
        let mut buffer = Buffer::local(patch, cx);
        buffer.set_capability(Capability::ReadOnly, cx);
        buffer
    })
}

pub(super) fn commit_preview(repo: Entity<Repository>, sha: Oid) -> PreviewUpdate {
    let load = Rc::new(move |cx: &mut App| {
        let diff = repo.read(cx).load_commit_diff(sha.to_string(), false, cx);
        cx.spawn(async move |cx| {
            let diff = diff.await?;
            let patch = cx
                .background_spawn(async move {
                    let mut patch = String::new();
                    for file in diff.files {
                        let name = file.path.as_unix_str();
                        patch.push_str(&format!("--- a/{name}\n+++ b/{name}\n"));
                        if file.is_binary {
                            patch.push_str("Binary file\n");
                        } else {
                            patch.push_str(&language::unified_diff(
                                file.old_text.as_deref().unwrap_or(""),
                                file.new_text.as_deref().unwrap_or(""),
                            ));
                        }
                    }
                    patch
                })
                .await;
            Ok(cx.update(|cx| {
                let buffer = patch_buffer(patch, cx);
                let anchor = buffer.read(cx).anchor_before(0);
                Location {
                    buffer,
                    range: anchor..anchor,
                }
            }))
        })
    });
    PreviewUpdate {
        source: PreviewSource::Deferred(load),
        match_location: None,
    }
}

fn file_history(
    w: &mut Workspace,
    line_only: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = w.active_item_as::<Editor>(cx) else {
        return;
    };
    let editor = editor.read(cx);
    let Some((buffer, anchor)) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
    else {
        return;
    };
    let Some((repo, path)) = w
        .project()
        .read(cx)
        .git_store()
        .read(cx)
        .repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
    else {
        return;
    };
    let line = line_only.then(|| buffer.read(cx).summary_for_anchor::<Point>(&anchor).row + 1);
    history(w, repo, LogSource::Path(path), line, window, cx);
}

pub(super) fn history(
    w: &mut Workspace,
    repo: Entity<Repository>,
    source: LogSource,
    line: Option<u32>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace = w.weak_handle();
    picker_preview::browse_with(
        w,
        "Find a commit…",
        move |query, cx| {
            let (tx, rx) = async_channel::bounded(128);
            repo.update(cx, |repo, cx| {
                repo.search_commits(
                    source.clone(),
                    SearchCommitArgs {
                        query: query.into(),
                        case_sensitive: false,
                        line,
                    },
                    tx,
                    cx,
                )
            });
            let repo = repo.clone();
            let workspace = workspace.clone();
            cx.spawn(async move |cx| {
                let mut ids = Vec::new();
                while ids.len() < 128 {
                    let Ok(id) = rx.recv().await else { break };
                    ids.push(id);
                }
                drop(rx);
                let pending = repo.update(cx, |repo, cx| {
                    ids.iter()
                        .map(|id| repo.fetch_commit_data(*id, true, cx).clone())
                        .collect::<Vec<_>>()
                });
                let commits = join_all(pending.into_iter().map(|data| async move {
                    match data {
                        CommitDataState::Loaded(data) => Some(data),
                        CommitDataState::Loading(Some(rx)) => rx.await.ok(),
                        _ => None,
                    }
                }))
                .await;
                Ok(ids
                    .into_iter()
                    .zip(commits)
                    .map(|(id, commit)| {
                        let label = commit.map_or_else(
                            || id.display_short(),
                            |c| format!("{}  {}", id.display_short(), c.subject),
                        );
                        let repo = repo.clone();
                        let workspace = workspace.clone();
                        SourceEntry::new(label, commit_preview(repo.clone(), id)).on_open(
                            move |window, cx| {
                                CommitView::open(
                                    id.to_string(),
                                    repo.downgrade(),
                                    workspace.clone(),
                                    CommitViewOptions::default(),
                                    window,
                                    cx,
                                );
                            },
                        )
                    })
                    .collect())
            })
        },
        window,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hunks_and_files_keep_their_patch_positions() {
        let patch = "diff --git a/a b/a\n@@ -1 +1 @@ first\n-a\n+b\n@@ -8 +8 @@ second\ndiff --git a/b c b/b c\n@@ -1 +1 @@";
        assert_eq!(
            patch_locations(patch, Changes::Files),
            [(0, "a".into()), (5, "b c".into())]
        );
        assert_eq!(
            patch_locations(patch, Changes::Hunks)
                .iter()
                .map(|(row, _)| *row)
                .collect::<Vec<_>>(),
            [1, 4, 6]
        );
    }
}
