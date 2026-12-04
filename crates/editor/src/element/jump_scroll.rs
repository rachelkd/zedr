use super::{EditorElement, EditorSnapshot};
use crate::{Autoscroll, Editor, scroll::NavigationScroll};
use gpui::{App, Pixels, Size, Window};
use std::{cell::Cell, time::Instant};

type ScrollRequest = Option<(Autoscroll, bool)>;

/// Both halves of a split diff paint the same sample, even if a long jump crosses
/// its midpoint between their prepaints.
#[derive(Default)]
pub(crate) struct SplitScrollFrame {
    sample: Cell<Option<(JumpScroll, Option<f64>)>>,
}

impl SplitScrollFrame {
    pub(crate) fn reset(&self) {
        self.sample.set(None);
    }
}

#[derive(Clone, Copy)]
struct JumpScroll {
    from: f64,
    target: f64,
    started: Instant,
    horizontal: ScrollRequest,
}

impl JumpScroll {
    fn at(row: f64, now: Instant) -> Self {
        Self {
            from: row,
            target: row,
            started: now,
            horizontal: None,
        }
    }

    fn position(&self, now: Instant, page: f64) -> Option<f64> {
        let distance = self.target - self.from;
        let travel = distance.abs().min(2. * page);
        let duration = (travel * 0.010).min(0.200);
        let elapsed = now.duration_since(self.started).as_secs_f64();
        if elapsed >= duration {
            return None;
        }
        // On very long jumps, show the code leaving and arriving instead of flashing
        // thousands of unrelated lines between frames.
        let progress = elapsed / duration;
        let travel = travel.copysign(distance);
        Some(if progress < 0.5 {
            self.from + travel * progress
        } else {
            self.target - travel * (1. - progress)
        })
    }

    fn frame(
        &mut self,
        target: f64,
        page: f64,
        navigation: bool,
        request: ScrollRequest,
        now: Instant,
    ) -> (Option<f64>, ScrollRequest) {
        if self.target != target {
            let from = self.position(now, page).unwrap_or(self.target);
            let animate = navigation && (target - self.target).abs() > 1.;
            *self = Self::at(target, now);
            if animate {
                self.from = from;
            }
        }
        self.finish_frame(self.position(now, page), request)
    }

    fn finish_frame(
        &mut self,
        top: Option<f64>,
        request: ScrollRequest,
    ) -> (Option<f64>, ScrollRequest) {
        if let Some(top) = top {
            // Horizontal autoscroll needs the destination line's shaped text.
            self.horizontal = request.or(self.horizontal);
            (Some(top), None)
        } else {
            self.from = self.target;
            (None, request.or(self.horizontal.take()))
        }
    }
}

impl EditorElement {
    pub(super) fn jump_scroll_frame(
        &self,
        snapshot: &EditorSnapshot,
        size: Size<Pixels>,
        line_height: Pixels,
        navigation_scroll: NavigationScroll,
        request: ScrollRequest,
        window: &mut Window,
        cx: &App,
    ) -> (Option<f64>, ScrollRequest) {
        let editor = self.editor.read(cx);
        if !snapshot.mode.is_full()
            || editor.leader_id.is_some()
            || (self.split_scroll.is_none()
                && !editor.focus_handle.contains_focused(window, cx)
                && editor.workspace().is_some_and(|workspace| {
                    workspace.read(cx).active_item_as::<Editor>(cx).as_ref() != Some(&self.editor)
                }))
        {
            return (None, request);
        }

        let buffer = snapshot.buffer_snapshot();
        let same_layout = editor.last_position_map.as_ref().is_some_and(|last| {
            let previous = last.snapshot.buffer_snapshot();
            last.size == size
                && last.line_height == line_height
                && match (previous.as_singleton(), buffer.as_singleton()) {
                    // Loading diff metadata can bump the multibuffer edit count without editing the file.
                    (Some(a), Some(b)) => {
                        a.remote_id() == b.remote_id() && a.version() == b.version()
                    }
                    _ => {
                        previous.edit_count() == buffer.edit_count()
                            && previous.trailing_excerpt_update_count()
                                == buffer.trailing_excerpt_update_count()
                    }
                }
        });
        let origin = match navigation_scroll {
            NavigationScroll::FromTab(anchor) if buffer.can_resolve(&anchor.anchor) => {
                Some(anchor.scroll_position(snapshot).y)
            }
            _ => None,
        };
        let target = snapshot.scroll_position().y;
        let page = f64::from(size.height / line_height);
        let now = cx.background_executor().now();
        let id = ("jump-scroll", self.editor.entity_id()).into();
        window.with_global_id(id, |id, window| {
            // GPUI drops this state when the editor leaves the rendered frame.
            window.with_element_state(id, |state: Option<JumpScroll>, window| {
                let mut scroll = origin
                    .map(|row| JumpScroll::at(row, now))
                    .or(state)
                    .unwrap_or_else(|| JumpScroll::at(target, now));
                if let Some((mut shared, top)) = self
                    .split_scroll
                    .as_ref()
                    .and_then(|split| split.sample.get())
                {
                    // Horizontal autoscroll belongs to each editor independently.
                    shared.horizontal = scroll.horizontal.filter(|_| scroll.target == target);
                    return (shared.finish_frame(top, request), shared);
                }
                let frame = if cx.reduce_motion() || (!same_layout && origin.is_none()) {
                    let pending = scroll.horizontal.take().filter(|_| scroll.target == target);
                    scroll = JumpScroll::at(target, now);
                    (None, request.or(pending))
                } else {
                    let navigation = !matches!(navigation_scroll, NavigationScroll::None)
                        || request.is_some_and(|(_, local)| local);
                    scroll.frame(target, page, navigation, request, now)
                };
                if let Some(split) = &self.split_scroll {
                    split.sample.set(Some((scroll, frame.0)));
                }
                if frame.0.is_some() {
                    window.request_animation_frame();
                }
                (frame, scroll)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn jump_scroll_retargets_and_yields_to_direct_input() {
        let start = Instant::now();
        let halfway = start + Duration::from_millis(50);
        let mut scroll = JumpScroll::at(0., start);
        let request = Some((Autoscroll::center(), true));
        assert_eq!(
            scroll.frame(10., 30., true, request, start),
            (Some(0.), None)
        );
        assert_eq!(
            scroll.frame(10., 30., false, None, halfway),
            (Some(5.), None)
        );
        assert_eq!(
            scroll.frame(2., 30., true, request, halfway),
            (Some(5.), None)
        );
        assert_eq!(scroll.frame(6., 30., false, None, halfway), (None, None));
        assert_eq!(
            scroll.frame(7., 30., true, request, halfway),
            (None, request)
        );
    }

    #[test]
    fn jump_scroll_bounds_long_jumps_and_preserves_the_horizontal_request() {
        let start = Instant::now();
        let mut scroll = JumpScroll::at(10000., start);
        let request = Some((Autoscroll::center(), true));
        for (ms, expected) in [(0, 10000.), (50, 9985.), (150, 15.)] {
            let now = start + Duration::from_millis(ms);
            let (top, deferred) = scroll.frame(0., 30., true, request, now);
            assert!((top.unwrap() - expected).abs() < 1e-9);
            assert_eq!(deferred, None);
        }
        let end = start + Duration::from_millis(200);
        assert_eq!(scroll.frame(0., 30., false, None, end), (None, request));
        assert_eq!(scroll.frame(0., 30., false, None, end), (None, None));
    }
}
