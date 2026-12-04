use editor::display_map::HighlightKey;
use gpui::{App, Context, Window, prelude::*};
use language::Point;
use picker::PreviewUpdate;
use picker_preview::{SourceEntry, browse, browse_task};
use std::rc::Rc;
use workspace::Workspace;

pub(super) fn buffer_lines(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace.active_item_as::<editor::Editor>(cx) else {
        return;
    };
    let Some(buffer) = editor.read(cx).active_buffer(cx) else {
        return;
    };
    let snapshot = buffer.read(cx).text_snapshot();
    let lines = cx.background_spawn(async move {
        (0..=snapshot.max_point().row)
            .map(|row| {
                let start = Point::new(row, 0);
                let end = Point::new(row, snapshot.line_len(row));
                let line: String = snapshot.text_for_range(start..end).collect();
                let range = picker::MatchLocation {
                    anchor_range: snapshot.anchor_before(start)..snapshot.anchor_after(end),
                    range: snapshot.point_to_offset(start)..snapshot.point_to_offset(end),
                };
                (format!("{}  {}", row + 1, line), range)
            })
            .collect::<Vec<_>>()
    });
    let rows = cx.spawn(async move |_, _| {
        Ok(lines
            .await
            .into_iter()
            .map(|(label, range)| {
                SourceEntry::new(label, PreviewUpdate::from_buffer(buffer.clone(), range))
            })
            .collect())
    });
    browse_task(workspace, "Find a line in this buffer…", rows, window, cx);
}

pub(super) fn jumps(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().read(cx);
    let mut jumps = Vec::new();
    workspace
        .active_pane()
        .read(cx)
        .nav_history()
        .for_each_entry(cx, &mut |entry, (path, abs)| {
            let Some(point) = editor::Editor::navigation_position(entry) else {
                return;
            };
            let Some(abs) = abs.or_else(|| project.absolute_path(&path, cx)) else {
                return;
            };
            jumps.push((entry.timestamp, abs, point));
        });
    jumps.sort_by_key(|(time, _, _)| std::cmp::Reverse(*time));
    let rows = jumps
        .into_iter()
        .map(|(_, path, point)| {
            SourceEntry::new(
                format!("{}:{}:{}", path.display(), point.row + 1, point.column + 1),
                PreviewUpdate::from_path_at(path, point),
            )
        })
        .collect();
    browse(workspace, "Find a jump…", rows, window, cx);
}

pub(super) fn undo_history(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(buffer) = workspace
        .active_item_as::<editor::Editor>(cx)
        .and_then(|editor| editor.read(cx).active_buffer(cx))
    else {
        return;
    };
    let snapshot = buffer.read(cx).text_snapshot();
    let rows = buffer
        .read(cx)
        .undo_history()
        .map(|(redo, transaction)| {
            let before = transaction.start.clone();
            let mut after = before.clone();
            for edit in &transaction.edit_ids {
                after.observe(*edit);
            }
            let snapshot = snapshot.clone();
            let load = Rc::new(move |cx: &mut App| {
                let (snapshot, before, after) = (snapshot.clone(), before.clone(), after.clone());
                let task = cx.background_spawn(async move {
                    language::unified_diff(
                        &snapshot.rope_for_version(&before).to_string(),
                        &snapshot.rope_for_version(&after).to_string(),
                    )
                });
                cx.spawn(async move |cx| {
                    let patch = task.await;
                    Ok(cx.update(|cx| {
                        let buffer = cx.new(|cx| {
                            let mut buffer = language::Buffer::local(patch, cx);
                            buffer.set_capability(language::Capability::ReadOnly, cx);
                            buffer
                        });
                        let anchor = buffer.read(cx).anchor_before(0);
                        language::Location {
                            buffer,
                            range: anchor..anchor,
                        }
                    }))
                })
            });
            let stack = if redo { "Redo" } else { "Undo" };
            SourceEntry::new(
                format!(
                    "{stack} #{} · {} edit(s)",
                    transaction.id.value,
                    transaction.edit_ids.len()
                ),
                PreviewUpdate {
                    source: picker::PreviewSource::Deferred(load),
                    match_location: None,
                },
            )
        })
        .collect();
    browse(workspace, "Find an edit…", rows, window, cx);
}

pub(super) fn result_locations(
    workspace: &mut Workspace,
    file_only: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let current = workspace
        .active_item_as::<editor::Editor>(cx)
        .and_then(|editor| editor.read(cx).active_buffer(cx));
    let pane = workspace.active_pane().read(cx);
    let results = pane
        .activation_history()
        .iter()
        .rev()
        .filter_map(|entry| {
            pane.items()
                .find(|item| item.item_id() == entry.entity_id)?
                .act_as::<editor::Editor>(cx)
        })
        .find(|editor| !editor.read(cx).buffer().read(cx).is_singleton());
    let mut rows = Vec::new();
    if let Some(editor) = results {
        let editor = editor.read(cx);
        let multi = editor.buffer().read(cx);
        let snapshot = multi.snapshot(cx);
        let matches = [HighlightKey::ProjectSearchView, HighlightKey::Editor]
            .into_iter()
            .map(|key| editor.background_highlight_ranges(key))
            .find(|ranges| !ranges.is_empty());
        let ranges: Box<dyn Iterator<Item = _> + '_> = match matches {
            Some(matches) => Box::new(matches.iter().filter_map(|r| {
                snapshot
                    .anchor_range_to_buffer_anchor_range(r.clone())
                    .map(|(_, range)| range)
            })),
            None => Box::new(snapshot.excerpts().map(|excerpt| excerpt.primary)),
        };
        for range in ranges {
            let Some(buffer) = multi.buffer(range.start.buffer_id) else {
                continue;
            };
            if file_only && current.as_ref() != Some(&buffer) {
                continue;
            }
            let Some(snapshot) = snapshot.buffer_for_id(range.start.buffer_id) else {
                continue;
            };
            let point = snapshot.summary_for_anchor::<Point>(&range.start);
            let path = snapshot.resolve_file_path(false, cx).unwrap_or_default();
            let line: String = snapshot
                .text_for_range(
                    Point::new(point.row, 0)..Point::new(point.row, snapshot.line_len(point.row)),
                )
                .collect();
            rows.push(SourceEntry::new(
                format!("{}:{}  {}", path, point.row + 1, line.trim()),
                PreviewUpdate::from_location(&language::Location { buffer, range }, cx),
            ));
        }
    }
    browse(workspace, "Find a result location…", rows, window, cx);
}
