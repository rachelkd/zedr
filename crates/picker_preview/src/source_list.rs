//! Searchable locations for sources that already have a list of results.
use futures::FutureExt as _;
use std::{ops::Range, rc::Rc, sync::Arc};

use fuzzy::StringMatchCandidate;
use gpui::{App, Context, DismissEvent, Entity, Task, Window, prelude::*};
use language::{Anchor, Buffer, LanguageAwareStyling};
use picker::{Picker, PickerDelegate, PreviewUpdate};
use ui::{LabelLike, ListItem, prelude::*};
use workspace::Workspace;

const MAX_MATCH_CONTEXT_BYTES: usize = 512;

/// Byte range around the match to render: a bounded slice of the matched line so rendering never scales with line length.
fn matched_line_window(
    snapshot: &language::BufferSnapshot,
    match_range: &Range<usize>,
    column: u32,
) -> Range<usize> {
    let line_start = match_range.start.saturating_sub(column as usize);
    let row = snapshot.offset_to_point(match_range.start).row;
    let line_end = snapshot.point_to_offset(language::Point::new(row, snapshot.line_len(row)));
    let start = snapshot.clip_offset(
        match_range
            .start
            .saturating_sub(MAX_MATCH_CONTEXT_BYTES)
            .max(line_start),
        language::Bias::Left,
    );
    let end = snapshot.clip_offset(
        match_range
            .end
            .saturating_add(MAX_MATCH_CONTEXT_BYTES)
            .min(line_end),
        language::Bias::Right,
    );
    start..end
}

/// Paint the visible source from the current parse, including when a file first opens.
pub fn matched_source_line(
    buffer: &Entity<Buffer>,
    anchors: &Range<Anchor>,
    cx: &App,
) -> gpui::StyledText {
    let snapshot = buffer.read(cx).snapshot();
    let start = snapshot.offset_for_anchor(&anchors.start);
    let end = snapshot.offset_for_anchor(&anchors.end);
    let range = start.min(end)..start.max(end);
    let column = snapshot.offset_to_point(range.start).column;
    let window = matched_line_window(&snapshot, &range, column);
    let text: String = snapshot.text_for_range(window.clone()).collect();
    let visible = if window.start == range.start - column as usize {
        text.trim_start()
    } else {
        &text
    };
    let start = window.end - visible.len();

    let syntax = cx.theme().syntax();
    let mut offset = 0;
    let highlights = snapshot
        .chunks(
            start..window.end,
            LanguageAwareStyling {
                tree_sitter: true,
                diagnostics: false,
            },
        )
        .filter_map(|chunk| {
            let first = offset;
            offset += chunk.text.len();
            let style = syntax.get(chunk.syntax_highlight_id?)?;
            Some((first..offset, *style))
        });
    let matched =
        range.start.clamp(start, window.end) - start..range.end.clamp(start, window.end) - start;
    let style = gpui::HighlightStyle {
        background_color: Some(cx.theme().colors().search_match_background),
        font_weight: Some(gpui::FontWeight::BOLD),
        ..Default::default()
    };
    gpui::StyledText::new(visible.to_owned())
        .with_highlights(gpui::combine_highlights(highlights, [(matched, style)]))
}

/// A numbered, syntax-highlighted match in a source picker.
pub fn source_line_item(
    index: usize,
    line_number: u32,
    max_line_number: u32,
    line: gpui::StyledText,
    window: &Window,
    cx: &App,
) -> ListItem {
    let digits = max_line_number.max(1).ilog10() + 1;
    let style = ui::utils::buffer_text_style(cx);
    let font_id = window.text_system().resolve_font(&style.font());
    let digit_width = window.text_system().layout_width(
        font_id,
        style.font_size.to_pixels(window.rem_size()),
        '0',
    );
    ListItem::new(index).inset(true).child(
        h_flex()
            .debug_selector(|| format!("source-match-{index}"))
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .flex_none()
                    .w(digit_width * digits as f32)
                    .justify_end()
                    .child(
                        Label::new(line_number.to_string())
                            .size(LabelSize::Buffer)
                            .buffer_font(cx)
                            .color(Color::Muted),
                    ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    LabelLike::new()
                        .size(LabelSize::Buffer)
                        .buffer_font(cx)
                        .truncate()
                        .child(line),
                ),
            ),
    )
}

#[derive(Clone)]
pub struct SourceEntry {
    label: SharedString,
    pub preview: PreviewUpdate,
    promote: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
}

impl SourceEntry {
    pub fn new(label: String, preview: PreviewUpdate) -> Self {
        Self {
            label: label.into(),
            preview,
            promote: None,
        }
    }
    pub fn on_open(mut self, promote: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.promote = Some(Rc::new(promote));
        self
    }
}

pub fn browse(
    workspace: &mut Workspace,
    title: &'static str,
    entries: Vec<SourceEntry>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    browse_task(workspace, title, Task::ready(Ok(entries)), window, cx)
}

pub fn browse_task(
    workspace: &mut Workspace,
    title: &'static str,
    task: Task<anyhow::Result<Vec<SourceEntry>>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let entries = async move {
        let entries = task.await.map_err(|e| e.to_string())?;
        let candidates = entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| StringMatchCandidate::new(ix, &entry.label))
            .collect::<Vec<_>>();
        Ok::<_, String>(Rc::new((entries, candidates)))
    }
    .boxed_local()
    .shared();
    browse_with(
        workspace,
        title,
        move |query, cx| {
            let entries = entries.clone();
            let executor = cx.background_executor().clone();
            cx.spawn(async move |_| {
                let data = entries.await.map_err(anyhow::Error::msg)?;
                let (entries, candidates) = data.as_ref();
                let indices = if query.is_empty() {
                    (0..entries.len()).collect()
                } else {
                    fuzzy::match_strings(
                        candidates,
                        &query,
                        false,
                        true,
                        256,
                        &Default::default(),
                        executor,
                    )
                    .await
                    .into_iter()
                    .map(|m| m.candidate_id)
                    .collect::<Vec<_>>()
                };
                Ok(indices.into_iter().map(|ix| entries[ix].clone()).collect())
            })
        },
        window,
        cx,
    );
}

type FindSources = Box<dyn Fn(String, &mut App) -> Task<anyhow::Result<Vec<SourceEntry>>>>;

pub fn browse_with(
    workspace: &mut Workspace,
    title: &'static str,
    find: impl Fn(String, &mut App) -> Task<anyhow::Result<Vec<SourceEntry>>> + 'static,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    workspace.toggle_modal(window, cx, move |window, cx| {
        let delegate = Sources {
            title,
            find: Box::new(find),
            rows: Vec::new(),
            selected: 0,
            error: None,
        };
        let preview = super::editor_preview(project, window, cx);
        Picker::uniform_list_with_preview(delegate, preview, window, cx)
    });
}

struct Sources {
    title: &'static str,
    find: FindSources,
    rows: Vec<SourceEntry>,
    error: Option<SharedString>,
    selected: usize,
}

impl PickerDelegate for Sources {
    const SOURCE_NAVIGATION: bool = true;
    type ListItem = ListItem;

    fn name() -> &'static str {
        "source locations"
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        self.title.into()
    }
    fn match_count(&self) -> usize {
        self.rows.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected = ix;
        cx.notify();
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let task = (self.find)(query, cx);
        cx.spawn(async move |picker, cx| {
            let result = task.await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.error = result.as_ref().err().map(|e| e.to_string().into());
                    picker.delegate.rows = result.unwrap_or_default();
                    picker.delegate.selected = 0;
                    cx.notify();
                })
                .ok();
        })
    }
    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        self.error.clone().or_else(|| Some("No matches".into()))
    }
    fn try_get_preview_data_for_match(&self, _: &App) -> Option<PreviewUpdate> {
        Some(self.rows.get(self.selected)?.preview.clone())
    }
    fn open_in_new_tab(
        &mut self,
        preview: &picker::Preview,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) {
        if let Some(promote) = self
            .rows
            .get(self.selected)
            .and_then(|row| row.promote.as_ref())
        {
            promote(window, cx);
        } else if !preview.open_in_new_tab(window, cx) {
            return;
        }
        cx.emit(DismissEvent);
    }
    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        window.dispatch_action(Box::new(picker::OpenInNewTab), cx);
    }
    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}
    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let result = self.rows.get(ix)?;
        Some(
            ListItem::new(ix).inset(true).toggle_state(selected).child(
                Label::new(result.label.clone())
                    .size(LabelSize::Buffer)
                    .truncate(),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gpui::test]
    fn test_matched_line_window_is_bounded(cx: &mut gpui::TestAppContext) {
        let long_line = "abcdefghij".repeat(1_000_000);
        let buffer = cx.new(|cx| language::Buffer::local(long_line, cx));
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let match_range = 5_000_000..5_000_003;
            let column = match_range.start as u32; // single line, so column equals the offset
            let window = matched_line_window(&snapshot, &match_range, column);

            assert!(window.start <= match_range.start && window.end >= match_range.end);
            assert!(window.len() <= 2 * MAX_MATCH_CONTEXT_BYTES + match_range.len());
        });

        let buffer = cx.new(|cx| language::Buffer::local("    let foo = bar;", cx));
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let match_range = 8..11; // "foo"
            let window = matched_line_window(&snapshot, &match_range, match_range.start as u32);
            assert_eq!(window, 0..snapshot.len());
        });
    }
}
