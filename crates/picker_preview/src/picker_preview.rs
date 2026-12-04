//! The editor-backed implementation of [`picker::PreviewBackend`].

mod source_list;
pub use source_list::{
    SourceEntry, browse, browse_task, browse_with, matched_source_line, source_line_item,
};

use std::{ops::Range, sync::Arc};

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement, StyledText, Subscription, Task,
    Window,
};
use language::{
    AnchorRangeExt as _, Bias, Buffer, HighlightedText, HighlightedTextBuilder, ToPoint,
};
use picker::{MatchLocation, PreviewBackend, PreviewLayout, PreviewSource, PreviewUpdate};
use project::{Project, ProjectPath, Symbol, Worktree};
use rope::Point;
use settings::Settings;
use ui::{ActiveTheme, Color, Divider, div, prelude::*, utils::WithRemSize, v_flex};

use editor::{Editor, EditorSettings, RowHighlightOptions, display_map::HighlightKey};
use multi_buffer::{
    Anchor, Event as MultiBufferEvent, MultiBuffer, MultiBufferOffset, ToPoint as _,
};

pub fn editor_location(editor: &Entity<Editor>, cx: &App) -> Option<PreviewUpdate> {
    let editor = editor.read(cx);
    let anchor = editor.selections.newest_anchor().head();
    let (buffer, anchor) = editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(anchor, cx)?;
    Some(PreviewUpdate::from_location(
        &language::Location {
            buffer,
            range: anchor..anchor,
        },
        cx,
    ))
}

pub fn editor_preview(
    project: Entity<Project>,
    window: &mut Window,
    cx: &mut App,
) -> Arc<dyn PreviewBackend> {
    Arc::new(EditorPreviewHandle(
        cx.new(|cx| EditorPreview::new(project, window, cx)),
    ))
}

struct EditorPreviewHandle(Entity<EditorPreview>);

impl PreviewBackend for EditorPreviewHandle {
    fn open_in_new_tab(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(target) = self.0.read(cx).target.clone() else {
            return false;
        };
        let Some(workspace) = workspace::Workspace::for_window(window, cx) else {
            return false;
        };
        workspace.update(cx, |workspace, cx| {
            if let Some(range) = target.matched_range {
                let location = language::Location {
                    buffer: target.buffer,
                    range,
                };
                Editor::open_location_in_tab(workspace, location, None, window, cx);
            } else {
                workspace.open_project_item::<Editor>(
                    workspace::OpenInPane::Existing,
                    target.buffer,
                    true,
                    true,
                    true,
                    false,
                    window,
                    cx,
                );
            }
        });
        true
    }

    fn scroll(&self, pages: f32, window: &mut Window, cx: &mut App) {
        self.0
            .read(cx)
            .preview_editor
            .clone()
            .update(cx, |editor, cx| {
                editor.scroll_screen(&editor::scroll::ScrollAmount::Page(pages), window, cx);
            });
    }

    fn update(&self, update: PreviewUpdate, window: &mut Window, cx: &mut App) {
        self.0
            .update(cx, |content, cx| content.update(update, window, cx));
    }

    fn render(&self, layout: PreviewLayout, _: &mut App) -> AnyElement {
        if matches!(layout, PreviewLayout::Hidden) {
            return gpui::Empty.into_any_element();
        }
        v_flex()
            .size_full()
            .rounded_b_md()
            .when(matches!(layout, PreviewLayout::Right), |this| {
                this.rounded_t_md()
            })
            .child(self.0.clone())
            .into_any_element()
    }

    fn adjust_to_new_size(&self, window: &mut Window, cx: &mut App) {
        self.0.update(cx, |content, cx| {
            content.scroll_to_focus_match(false, window, cx)
        });
    }

    fn clear(&self, cx: &mut App) {
        self.0.update(cx, |content, cx| content.clear(cx));
    }
}

struct SearchMatchLineHighlight;

#[derive(Clone)]
struct PreviewTarget {
    buffer: Entity<Buffer>,
    matched_range: Option<Range<language::Anchor>>,
}

struct EditorPreview {
    project: Entity<Project>,
    _worktree: Option<Entity<Worktree>>,
    /// When set show a text message instead of a preview
    message: Option<HighlightedText>,
    preview_editor: Entity<Editor>,
    target: Option<PreviewTarget>,
    symbols: Vec<HighlightedText>,
    symbol_task: Task<()>,
    // An empty-EOF match should keep highlighting one row even after it gains text.
    single_row_highlight_anchor: Option<Anchor>,
    /// Store the load preview task so we have only one at the time
    pending_update: Task<()>,
    _multibuffer_subscription: Subscription,
}

impl EditorPreview {
    fn new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let preview_editor = cx.new(|cx: &mut Context<Editor>| {
            let capability = language::Capability::ReadWrite; // Later narrowed per buffer
            let multi_buffer = cx.new(|_| MultiBuffer::without_headers(capability));
            let mut editor = Editor::for_multibuffer(multi_buffer, None, window, cx);
            let editor_settings = EditorSettings::get_global(cx).clone();

            editor.set_read_only(true);
            editor.set_input_enabled(false);
            editor.disable_scrollbars_and_minimap(window, cx);
            editor.disable_inline_diagnostics();
            editor.disable_diagnostics(cx);
            editor.disable_expand_excerpt_buttons(cx);
            editor.disable_mouse_wheel_zoom();
            editor.set_show_gutter(editor_settings.gutter.line_numbers, cx); // needed for line numbers
            editor.set_show_line_numbers(editor_settings.gutter.line_numbers, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_bookmarks(false, cx);
            editor.set_show_code_actions(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_show_cursor_when_unfocused(true, cx);
            editor.set_soft_wrap_mode(language::language_settings::SoftWrap::None, cx);
            editor
        });

        let multi_buffer = preview_editor.read(cx).buffer().clone();
        let multibuffer_subscription =
            cx.subscribe(&multi_buffer, |this, _, event, cx| match event {
                MultiBufferEvent::Edited { .. } => this.refresh_single_row_highlight(cx),
                MultiBufferEvent::Reparsed(_) | MultiBufferEvent::LanguageChanged(..) => {
                    this.refresh_symbols(cx);
                }
                _ => {}
            });

        let mut this = Self {
            project,
            preview_editor,
            target: None,
            symbols: Vec::new(),
            symbol_task: Task::ready(()),
            _worktree: None,
            message: None,
            single_row_highlight_anchor: None,
            pending_update: Task::ready(()),
            _multibuffer_subscription: multibuffer_subscription,
        };
        this.clear(cx); // picker starts with no results.
        this
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.pending_update = Task::ready(());
        self.target = None;
        self.symbol_task = Task::ready(());
        self.symbols.clear();
        self.single_row_highlight_anchor = None;
        self._worktree = None;
        let mut message = HighlightedTextBuilder::default();
        message.push_plain("No results to preview");
        self.message = Some(message.build());
        cx.notify();
    }

    fn update(&mut self, update: PreviewUpdate, window: &mut Window, cx: &mut Context<Self>) {
        self.single_row_highlight_anchor = None;
        let PreviewUpdate {
            source,
            match_location: highlight,
        } = update;
        self.target = None;
        self.symbol_task = Task::ready(());
        self.symbols.clear();
        if !matches!(&source, PreviewSource::Path(_) | PreviewSource::PathAt(..)) {
            self._worktree = None;
        }

        // Keep the displayed file mounted while the next match resolves so it can scroll in place.
        if self.message.is_some()
            && matches!(
                &source,
                PreviewSource::Path(_)
                    | PreviewSource::PathAt(..)
                    | PreviewSource::Symbol(_)
                    | PreviewSource::Deferred(_)
            )
        {
            self.message = Some(HighlightedText {
                text: "Loading…".into(),
                ..Default::default()
            });
            cx.notify();
        }
        self.pending_update = Task::ready(());
        match source {
            PreviewSource::Path(abs_path) => {
                self.update_from_path(abs_path, None, window, cx);
            }
            PreviewSource::PathAt(abs_path, point) => {
                self.update_from_path(abs_path, Some(point), window, cx);
            }
            PreviewSource::Buffer(buffer) => {
                self.update_from_buffer(buffer, highlight, window, cx);
                cx.notify();
            }
            PreviewSource::Symbol(symbol) => {
                self.update_from_symbol(symbol, window, cx);
            }
            PreviewSource::Deferred(load) => {
                let task = load(cx);
                self.pending_update = cx.spawn_in(window, async move |preview, cx| {
                    let result = task.await;
                    preview
                        .update_in(cx, |preview, window, cx| match result {
                            Ok(location) => {
                                let update = PreviewUpdate::from_location(&location, cx);
                                preview.update_from_buffer(
                                    location.buffer,
                                    update.match_location,
                                    window,
                                    cx,
                                );
                                cx.notify();
                            }
                            Err(error) => {
                                preview.message = Some(HighlightedText {
                                    text: error.to_string().into(),
                                    ..Default::default()
                                });
                                cx.notify();
                            }
                        })
                        .ok();
                });
            }
            PreviewSource::Message(message) => {
                self.message = Some(message);
                cx.notify();
            }
        }
    }

    fn update_from_path(
        &mut self,
        abs_path: std::path::PathBuf,
        point: Option<Point>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worktree_task = self.project.update(cx, |project, cx| {
            project.find_or_create_worktree(&abs_path, false, cx)
        });

        self.pending_update = cx.spawn_in(window, async move |preview, cx| {
            let result = async {
                let (worktree, path) = worktree_task.await?;
                preview
                    .update(cx, |preview, cx| {
                        let project_path = ProjectPath {
                            worktree_id: worktree.read(cx).id(),
                            path,
                        };
                        preview._worktree = Some(worktree);
                        preview.project.update(cx, |project, cx| {
                            if let Some(buffer) = project.get_open_buffer(&project_path, cx) {
                                Task::ready(Ok(buffer))
                            } else {
                                project.open_buffer(project_path, cx)
                            }
                        })
                    })?
                    .await
            }
            .await;
            preview
                .update_in(cx, |preview, window, cx| {
                    match result {
                        Ok(buffer) => {
                            let highlight = point.map(|point| {
                                let buffer = buffer.read(cx);
                                let point = buffer.clip_point(point, Bias::Left);
                                let anchor = buffer.anchor_before(point);
                                let offset = buffer.point_to_offset(point);
                                MatchLocation {
                                    anchor_range: anchor..anchor,
                                    range: offset..offset,
                                }
                            });
                            preview.update_from_buffer(buffer, highlight, window, cx)
                        }
                        Err(error) => {
                            let mut message = HighlightedTextBuilder::default();
                            message.push_plain(error.root_cause().to_string());
                            preview.message = Some(message.build());
                        }
                    }
                    cx.notify();
                })
                .ok();
        });
    }

    fn update_from_symbol(&mut self, symbol: Symbol, window: &mut Window, cx: &mut Context<Self>) {
        let open_task = self.project.update(cx, |project, cx| {
            project.open_buffer_for_symbol(&symbol, cx)
        });

        self.pending_update = cx.spawn_in(window, async move |this, cx| {
            let result = open_task.await;
            this.update_in(cx, |this, window, cx| {
                let buffer = match result {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        this.message = Some(HighlightedText {
                            text: error.to_string().into(),
                            ..Default::default()
                        });
                        cx.notify();
                        return;
                    }
                };
                let snapshot = buffer.read(cx).text_snapshot();
                let start = snapshot.clip_point_utf16(symbol.range.start, Bias::Left);
                let end = snapshot.clip_point_utf16(symbol.range.end, Bias::Left);
                let highlight = MatchLocation {
                    anchor_range: snapshot.anchor_before(start)..snapshot.anchor_after(end),
                    range: snapshot.point_utf16_to_offset(start)
                        ..snapshot.point_utf16_to_offset(end),
                };
                this.update_from_buffer(buffer, Some(highlight), window, cx);
                cx.notify();
            })
            .ok();
        });
    }

    fn update_from_buffer(
        &mut self,
        buffer: Entity<Buffer>,
        highlight: Option<MatchLocation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.message = None;
        self.target = Some(PreviewTarget {
            buffer: buffer.clone(),
            matched_range: highlight.as_ref().map(|m| m.anchor_range.clone()),
        });
        self.refresh_symbols(cx);

        self.single_row_highlight_anchor = self.preview_editor.update(cx, |editor, cx| {
            let snapshot = buffer.read(cx).text_snapshot();
            let highlight_empty_last_line = highlight.as_ref().is_some_and(|highlight| {
                let max_point = snapshot.max_point();
                max_point.column == 0
                    && highlight.anchor_range.start.to_point(&snapshot) == max_point
                    && highlight.anchor_range.end.to_point(&snapshot) == max_point
            });

            let end = snapshot.max_point();
            let multi_buffer = editor.buffer().clone();
            multi_buffer.update(cx, |multi_buffer, cx| {
                if multi_buffer.all_buffers_iter().next().as_ref() == Some(&buffer) {
                    return;
                }
                multi_buffer.clear(cx);
                multi_buffer.set_excerpts_for_buffer(buffer, [Point::zero()..end], 0, cx);
            });

            editor.clear_row_highlights::<SearchMatchLineHighlight>();
            editor.clear_background_highlights(HighlightKey::PickerPreview, cx);

            let highlight = highlight?;

            let multibuffer_snapshot = multi_buffer.read(cx).snapshot(cx);
            let range = multibuffer_snapshot
                .anchor_in_excerpt(highlight.anchor_range.start)
                .zip(multibuffer_snapshot.anchor_in_excerpt(highlight.anchor_range.end))
                .map(|(start, end)| start..end)?;
            let single_row_highlight_anchor = highlight_empty_last_line.then_some(range.start);

            if !highlight_empty_last_line {
                editor.highlight_rows::<SearchMatchLineHighlight>(
                    range.clone(),
                    |cx| cx.theme().colors().editor_active_line_background,
                    RowHighlightOptions::default(),
                    cx,
                );
            }

            editor.highlight_background(
                HighlightKey::PickerPreview,
                &[range],
                |_, theme| theme.colors().search_match_background,
                cx,
            );
            single_row_highlight_anchor
        });
        self.refresh_single_row_highlight(cx);
        self.scroll_to_focus_match(true, window, cx);
    }

    fn refresh_symbols(&mut self, cx: &mut Context<Self>) {
        let Some(PreviewTarget {
            buffer,
            matched_range: Some(range),
        }) = &self.target
        else {
            return;
        };
        let position = range.start;
        let lsp_symbols =
            language::language_settings::LanguageSettings::for_buffer(buffer.read(cx), cx)
                .document_symbols
                .lsp_enabled()
                .then(|| {
                    self.project
                        .read(cx)
                        .lsp_store()
                        .update(cx, |store, cx| store.fetch_document_symbols(buffer, cx))
                });
        let buffer = buffer.clone();
        self.symbol_task = cx.spawn(async move |this, cx| {
            let mut items = match lsp_symbols {
                Some(request) => request.await,
                None => Vec::new(),
            };
            let (snapshot, syntax) = buffer.read_with(cx, |buffer, cx| {
                (buffer.snapshot(), cx.theme().syntax().clone())
            });
            let symbols = cx
                .background_spawn(async move {
                    let mut parent_depth = None;
                    items.retain(|item| {
                        if item.range.contains_anchor(position, &snapshot)
                            && parent_depth.is_none_or(|depth| item.depth > depth)
                        {
                            parent_depth = Some(item.depth);
                            true
                        } else {
                            false
                        }
                    });
                    if items.is_empty() {
                        items = snapshot.symbols_containing(position, Some(&syntax));
                    }
                    items
                        .into_iter()
                        .map(|item| HighlightedText {
                            text: item.text,
                            highlights: item.highlight_ranges,
                        })
                        .collect()
                })
                .await;
            this.update(cx, |this, cx| {
                this.symbols = symbols;
                cx.notify();
            })
            .ok();
        });
    }

    fn refresh_single_row_highlight(&self, cx: &mut Context<Self>) {
        let Some(anchor) = self.single_row_highlight_anchor else {
            return;
        };

        self.preview_editor.update(cx, |editor, cx| {
            editor.clear_row_highlights::<SearchMatchLineHighlight>();
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            if snapshot.can_resolve(&anchor) {
                let row = anchor.to_point(&snapshot).row;
                let start = snapshot.anchor_before(Point::new(row, 0));
                let max_point = snapshot.max_point();
                let end = if row < max_point.row {
                    snapshot.anchor_before(Point::new(row + 1, 0))
                } else if max_point.column == 0 {
                    // A zero-column endpoint excludes its row unless it is Max.
                    Anchor::Max
                } else {
                    snapshot.anchor_before(max_point)
                };

                editor.highlight_rows::<SearchMatchLineHighlight>(
                    start..end,
                    |cx| cx.theme().colors().editor_active_line_background,
                    RowHighlightOptions::default(),
                    cx,
                );
            }
            cx.notify();
        });
    }

    /// Keep the scroll as far left as possible while showing the match.
    /// Vertically center the match as much as possible
    fn scroll_to_focus_match(
        &mut self,
        navigate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview_editor.update(cx, |editor, cx| {
            let display_snapshot = editor.display_snapshot(cx);
            let buffer_snapshot = display_snapshot.buffer_snapshot();
            let search_range = buffer_snapshot.anchor_before(MultiBufferOffset(0))
                ..buffer_snapshot.anchor_after(buffer_snapshot.len());

            // There is at most one highlighted match in the preview, so take the
            // first background highlight range as the match to focus.
            let Some((range, _)) = editor
                .background_highlights_in_range(search_range, &display_snapshot, cx.theme())
                .into_iter()
                .next()
            else {
                return;
            };

            let target_row = range.start.row().0 as f64;
            let centered_y = editor
                .visible_line_count()
                .map_or(target_row, |visible_lines| {
                    (target_row - (visible_lines - 1.) / 2.).max(0.)
                });

            let start_column = range.start.column() as f64;
            let end_column = range.end.column() as f64;
            let centered_x = editor.visible_column_count().map_or(0., |visible_columns| {
                let min_x_for_end = (end_column - visible_columns + 1.).max(0.);
                min_x_for_end.min(start_column)
            });

            let position = gpui::point(centered_x, centered_y);
            if navigate {
                editor.navigate_to_scroll_position(position, window, cx);
            } else {
                editor.set_scroll_position(position, window, cx);
            }
        })
    }

    fn render_message(&self, message: &HighlightedText, cx: &App) -> impl IntoElement {
        // `with_highlights` inherits the container's text style (set below),
        // while keeping the message's own highlights (e.g. the file path in
        // the file finder's "Create new file" entry).
        let content = StyledText::new(message.text.clone())
            .with_highlights(message.highlights.iter().cloned())
            .into_any_element();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .font_ui(cx)
            .text_ui(cx)
            .text_color(Color::Muted.color(cx))
            .child(content)
    }

    fn occluded_editor(&self) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(self.preview_editor.clone())
            .child(
                div()
                    .id("picker-preview-editor")
                    .debug_selector(|| "navigation-preview".into())
                    .absolute()
                    .inset_0()
                    .block_mouse_except_scroll(),
            )
    }
}

impl Render for EditorPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(message) = &self.message {
            return self.render_message(message, cx).into_any_element();
        }
        v_flex()
            .size_full()
            .when(!self.symbols.is_empty(), |this| {
                let style = ui::utils::buffer_text_style(cx);
                let symbols = editor::breadcrumb_segments(
                    self.symbols.clone(),
                    Some(style.font()),
                    false,
                    window,
                    cx,
                );
                this.child(
                    picker::parts::header_row()
                        .id("preview-symbols")
                        .debug_selector(|| "preview-symbols".into())
                        .w_full()
                        .px_2()
                        .child(
                            WithRemSize::new(ui::editor_rem_size(style.font_size))
                                .text_ui(cx)
                                .child(symbols),
                        ),
                )
                .child(Divider::horizontal())
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(self.occluded_editor()),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::display_map::DisplayRow;
    use gpui::{TestAppContext, VisualTestContext};
    use std::ops::Range;
    use workspace::AppState;

    async fn init_preview(
        cx: &mut TestAppContext,
    ) -> (
        Entity<EditorPreview>,
        Entity<Buffer>,
        &mut VisualTestContext,
    ) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            app_state
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let buffer = cx.new(|cx| Buffer::local("header\n", cx));
        let cx = cx.add_empty_window();
        let preview = cx.update(|window, cx| cx.new(|cx| EditorPreview::new(project, window, cx)));
        (preview, buffer, cx)
    }

    fn show_match(
        preview: &Entity<EditorPreview>,
        buffer: &Entity<Buffer>,
        range: Range<Point>,
        cx: &mut VisualTestContext,
    ) {
        let location = buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.text_snapshot();
            // The bookmark picker uses left-biased endpoints, including at EOF.
            let start = snapshot.anchor_before(range.start);
            let end = snapshot.anchor_before(range.end);
            MatchLocation {
                anchor_range: start..end,
                range: snapshot.offset_for_anchor(&start)..snapshot.offset_for_anchor(&end),
            }
        });
        preview.update_in(cx, |preview, window, cx| {
            preview.update(
                PreviewUpdate::from_buffer(buffer.clone(), location),
                window,
                cx,
            );
        });
        cx.run_until_parked();
    }

    fn append_text(buffer: &Entity<Buffer>, text: &str, cx: &mut VisualTestContext) {
        buffer.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit([(end..end, text)], None, cx);
        });
        cx.run_until_parked();
    }

    fn highlighted_rows(
        preview: &Entity<EditorPreview>,
        cx: &mut VisualTestContext,
    ) -> Vec<DisplayRow> {
        let editor = preview.read_with(cx, |preview, _| preview.preview_editor.clone());
        editor.update_in(cx, |editor, window, cx| {
            editor
                .highlighted_display_rows(window, cx)
                .into_keys()
                .collect()
        })
    }

    #[gpui::test]
    async fn test_preview_symbol_path_tracks_the_highlight(cx: &mut TestAppContext) {
        let (preview, _, cx) = init_preview(cx).await;
        let buffer = cx.new(|cx| {
            Buffer::local(
                [
                    "impl Shape {",
                    "    fn area() {",
                    "        measure();",
                    "    }",
                    "    fn draw() {}",
                    "}",
                    "",
                    "// outside",
                ]
                .join("\n"),
                cx,
            )
        });
        let symbol_path = |cx: &mut VisualTestContext| {
            preview.read_with(cx, |preview, _| {
                preview
                    .symbols
                    .iter()
                    .map(|item| item.text.to_string())
                    .collect::<Vec<_>>()
            })
        };

        show_match(&preview, &buffer, Point::new(2, 8)..Point::new(2, 15), cx);
        assert!(symbol_path(cx).is_empty());
        buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(language::rust_lang()), cx)
        });
        cx.run_until_parked();
        assert_eq!(symbol_path(cx), ["impl Shape", "fn area"]);

        show_match(&preview, &buffer, Point::new(4, 7)..Point::new(4, 11), cx);
        assert_eq!(symbol_path(cx), ["impl Shape", "fn draw"]);
        show_match(&preview, &buffer, Point::new(7, 3)..Point::new(7, 6), cx);
        assert!(symbol_path(cx).is_empty());
        preview.update_in(cx, |preview, window, cx| {
            preview.update(
                PreviewUpdate {
                    source: PreviewSource::Buffer(buffer),
                    match_location: None,
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            symbol_path(cx).is_empty(),
            "whole-file previews have no selected symbol"
        );
    }

    #[gpui::test]
    async fn test_match_rows_and_preview_share_the_buffer_font_size(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal;
        use settings::SettingsStore;

        struct RowAndPreview {
            preview: Entity<EditorPreview>,
            row_text: Option<gpui::TextLayout>,
        }
        impl gpui::Render for RowAndPreview {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let line = StyledText::new("header");
                self.row_text = Some(line.layout().clone());
                v_flex()
                    .size_full()
                    .child(source_line_item(0, 1, 100, line, window, cx))
                    .child(
                        EditorPreviewHandle(self.preview.clone()).render(PreviewLayout::Right, cx),
                    )
            }
        }
        let (preview, buffer, cx) = init_preview(cx).await;
        cx.update(|window, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.theme.ui_font_size = Some(20.0.into());
                    settings.theme.buffer_font_size = Some(13.0.into());
                })
            });
            window.set_rem_size(px(20.));
        });
        let view = cx.update(|window, cx| {
            window.replace_root(cx, |_, _| RowAndPreview {
                preview: preview.clone(),
                row_text: None,
            })
        });
        show_match(&preview, &buffer, Point::zero()..Point::new(0, 6), cx);

        for expected in [px(13.), px(14.)] {
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let row_size = view.read_with(cx, |view, _| {
                view.row_text
                    .as_ref()
                    .unwrap()
                    .line_layout_for_index(0)
                    .unwrap()
                    .unwrapped_layout
                    .font_size
            });
            assert_eq!(row_size, expected);
            let editor = preview.read_with(cx, |preview, _| preview.preview_editor.clone());
            editor.update_in(cx, |editor, window, cx| {
                assert_eq!(
                    editor.style(cx).text.font_size.to_pixels(window.rem_size()),
                    expected
                );
            });
            cx.update(|_, cx| theme_settings::increase_buffer_font_size(cx));
        }
    }

    #[gpui::test]
    async fn test_source_preview_scrolls_through_the_entire_buffer(cx: &mut TestAppContext) {
        struct View(Entity<EditorPreview>);
        impl gpui::Render for View {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(EditorPreviewHandle(self.0.clone()).render(PreviewLayout::Right, cx))
            }
        }
        let (preview, buffer, cx) = init_preview(cx).await;
        append_text(&buffer, &"line\n".repeat(900), cx);
        cx.update(|window, cx| window.replace_root(cx, |_, _| View(preview.clone())));
        show_match(
            &preview,
            &buffer,
            Point::new(100, 0)..Point::new(100, 4),
            cx,
        );
        let editor = preview.read_with(cx, |preview, _| preview.preview_editor.clone());
        let top = |cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| editor.scroll_position(cx).y)
        };
        let painted_row = |cx: &mut VisualTestContext| {
            use gpui::EntityInputHandler as _;
            cx.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            });
            let center = cx
                .debug_bounds("navigation-preview")
                .expect("preview")
                .center();
            editor.update_in(cx, |editor, window, cx| {
                let offset = editor
                    .character_index_for_point(center, window, cx)
                    .expect("painted text");
                // The fixture is ASCII, so its UTF-16 and UTF-8 offsets are identical.
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .offset_to_point(MultiBufferOffset(offset))
                    .row
            })
        };
        let first = painted_row(cx);
        show_match(
            &preview,
            &buffer,
            Point::new(150, 0)..Point::new(150, 4),
            cx,
        );
        assert_eq!(painted_row(cx), first);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        let intermediate = painted_row(cx);
        assert!(
            first < intermediate && intermediate < 150,
            "{first} -> {intermediate} -> 150"
        );
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(210));
        assert!(painted_row(cx).abs_diff(150) <= 1);
        let other_buffer = cx.new(|cx| Buffer::local("file\n".repeat(900), cx));
        show_match(
            &preview,
            &other_buffer,
            Point::new(70, 0)..Point::new(70, 4),
            cx,
        );
        assert!(
            painted_row(cx).abs_diff(70) <= 1,
            "switching files positions directly at the match"
        );
        let start = top(cx);
        let position = cx
            .debug_bounds("navigation-preview")
            .expect("preview hitbox")
            .center();
        cx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Lines(gpui::point(0., -4.)),
            ..Default::default()
        });
        cx.run_until_parked();
        assert!(top(cx) > start);
        let preview = EditorPreviewHandle(preview);
        for _ in 0..80 {
            cx.update(|window, cx| preview.scroll(0.5, window, cx));
        }
        assert!(
            top(cx) > 700.,
            "the full file is scrollable beyond the initial match"
        );
    }

    #[gpui::test]
    async fn test_preview_highlights_empty_eof_row(cx: &mut TestAppContext) {
        let (preview, buffer, cx) = init_preview(cx).await;
        show_match(&preview, &buffer, Point::new(1, 0)..Point::new(1, 0), cx);

        assert_eq!(
            highlighted_rows(&preview, cx),
            vec![DisplayRow(1)],
            "a match on the empty EOF row should highlight that row",
        );
    }

    #[gpui::test]
    async fn test_preview_empty_eof_highlight_stays_on_one_row_after_edits(
        cx: &mut TestAppContext,
    ) {
        let (preview, buffer, cx) = init_preview(cx).await;
        show_match(&preview, &buffer, Point::new(1, 0)..Point::new(1, 0), cx);

        append_text(&buffer, "one\ntwo\n", cx);
        assert_eq!(
            highlighted_rows(&preview, cx),
            vec![DisplayRow(1)],
            "appending text without updating the preview must not extend the row highlight",
        );

        append_text(&buffer, "three\n", cx);
        assert_eq!(highlighted_rows(&preview, cx), vec![DisplayRow(1)]);

        buffer.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit([("header\n".len()..end, "")], None, cx);
        });
        cx.run_until_parked();
        assert_eq!(highlighted_rows(&preview, cx), vec![DisplayRow(1)]);

        append_text(&buffer, "last", cx);
        assert_eq!(highlighted_rows(&preview, cx), vec![DisplayRow(1)]);
    }

    #[gpui::test]
    async fn test_preview_ordinary_match_replaces_single_row_highlight(cx: &mut TestAppContext) {
        let (preview, buffer, cx) = init_preview(cx).await;
        show_match(&preview, &buffer, Point::new(1, 0)..Point::new(1, 0), cx);
        show_match(&preview, &buffer, Point::new(0, 0)..Point::new(0, 6), cx);
        assert_eq!(highlighted_rows(&preview, cx), vec![DisplayRow(0)]);

        buffer.update(cx, |buffer, cx| {
            buffer.edit([(3..3, "\n")], None, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            highlighted_rows(&preview, cx),
            vec![DisplayRow(0), DisplayRow(1)],
            "an ordinary match should retain its range semantics after switching from an EOF match",
        );
    }

    #[gpui::test]
    async fn test_preview_clear_stops_single_row_highlight_updates(cx: &mut TestAppContext) {
        let (preview, buffer, cx) = init_preview(cx).await;
        show_match(&preview, &buffer, Point::new(1, 0)..Point::new(1, 0), cx);
        let editor = preview.read_with(cx, |preview, _| preview.preview_editor.clone());
        let ranges_before_clear = editor.read_with(cx, |editor, cx| {
            editor
                .highlighted_rows::<SearchMatchLineHighlight>(cx)
                .map(|(range, _)| range)
                .collect::<Vec<_>>()
        });

        preview.update(cx, |preview, cx| preview.clear(cx));
        append_text(&buffer, "one\ntwo\n", cx);
        assert!(preview.read_with(cx, |preview, _| preview.message.is_some()));

        // Clearing hides the editor rather than removing its highlights. Subsequent edits
        // must not recompute the hidden editor's single-row highlight.
        let ranges_after_edit = editor.read_with(cx, |editor, cx| {
            editor
                .highlighted_rows::<SearchMatchLineHighlight>(cx)
                .map(|(range, _)| range)
                .collect::<Vec<_>>()
        });
        assert_eq!(ranges_after_edit, ranges_before_clear);
    }
}
