//! Visibility evidence belongs to a mounted answer body, not its virtual index.
use super::*;
use cctg_client_core::{
    Preview, ReadWindow,
    proto::{AnswerId, UnreadTopic},
};
use std::{cell::RefCell, rc::Weak};

type Rect = [f32; 4];

struct Body {
    id: AnswerId,
    stamp: ReadWindow,
    rect: Weak<Live<Rect>>,
}

struct Progress {
    id: AnswerId,
    size: [f32; 2],
    through: f32,
}

#[derive(Default)]
pub(super) struct Reading {
    viewport: std::cell::OnceCell<Live<Rect>>,
    mounted: RefCell<HashMap<usize, Body>>,
    progress: Option<Progress>,
    armed: Option<(ReadWindow, f64)>,
}

impl Reading {
    fn pause(&mut self) {
        self.armed = None;
        self.progress = None;
    }

    fn covers(
        &mut self,
        id: AnswerId,
        [x, y, w, h]: Rect,
        [left, top, width, height]: Rect,
    ) -> bool {
        if w <= 0. || h <= 0. || height <= 0. || x < left - 0.5 || x + w > left + width + 0.5 {
            return false;
        }
        let start = (top - y).max(0.);
        let end = (top + height - y).min(h);
        if end <= start {
            return false;
        }
        if h <= height {
            return start <= 0.5 && end >= h - 0.5;
        }
        // Only one taller-than-viewport body can be read from its start
        // at a time. A jump past an unseen middle never bridges the gap.
        if self
            .progress
            .as_ref()
            .is_none_or(|p| p.id != id || p.size != [w, h])
        {
            if start > 0.5 {
                return false;
            }
            self.progress = Some(Progress {
                id,
                size: [w, h],
                through: 0.,
            });
        }
        let Some(p) = &mut self.progress else {
            return false;
        };
        if start <= p.through + 0.5 {
            p.through = p.through.max(end);
        }
        p.through >= h - 0.5
    }
}

#[derive(Default)]
pub(super) struct Visit {
    boundary: Option<(u64, AnswerId)>,
    jump: Option<(AnswerId, u8)>,
    failed: bool,
    preview: bool,
}

impl State {
    pub(crate) fn drawn_viewport(&self) -> &Live<Rect> {
        self.scroll
            .reading
            .viewport
            .get_or_init(|| Live::new([0.; 4]))
    }

    pub(crate) fn window_focus(&mut self, focused: bool, tx: &mut Tx) {
        self.window_focused = focused;
        self.scroll.reading.pause();
        tx.wake_after(Duration::ZERO);
    }

    pub(crate) fn visibility(&mut self, _: bool, tx: &mut Tx) {
        self.scroll.reading.pause();
        tx.wake_after(Duration::ZERO);
    }

    pub(crate) fn preview(&self) -> Option<&Preview> {
        self.client.feeds().preview(self.open.as_ref()?)
    }

    pub(crate) fn open_topic(&self) -> Option<&UnreadTopic> {
        let key = self.open.as_ref().filter(|k| k.agent.is_none())?;
        self.client.unread().fresh(self.selected?, &key.session)
    }

    fn answer_id(&self, i: usize) -> Option<AnswerId> {
        if !matches!(self.rows.get(i), Some(Row::Answer { .. })) {
            return None;
        }
        match *self.row_ids.get(i)? {
            RowId::Item { offset, index } => Some(AnswerId { offset, index }),
            RowId::InProgress => None,
        }
    }

    pub(crate) fn separator(&self, i: usize) -> bool {
        self.visit
            .boundary
            .is_some_and(|(_, id)| self.answer_id(i) == Some(id))
    }

    pub(crate) fn jump_failed(&self) -> bool {
        self.visit.failed
    }

    pub(super) fn project(&mut self, next: &cctg_client_core::ProjectedRows) {
        // An append need not restart a long read, but reclassification,
        // removal or a same-sized content replacement must.
        if let Some(progress) = &self.scroll.reading.progress {
            let id = RowId::Item {
                offset: progress.id.offset,
                index: progress.id.index,
            };
            let previous = self
                .row_ids
                .iter()
                .position(|k| *k == id)
                .and_then(|i| self.rows.get(i));
            let new = next
                .ids
                .iter()
                .position(|k| *k == id)
                .and_then(|i| next.rows.get(i));
            if !matches!((previous,new), (Some(Row::Answer{text:a,..}),Some(Row::Answer{text:b,..})) if a==b)
            {
                self.scroll.reading.progress = None;
            }
        }
        self.scroll.reading.armed = None;
        self.scroll.reading.mounted.get_mut().clear();
    }

    pub(super) fn sync_visit(&mut self, tx: &mut Tx) {
        if !self.client.unread().supported() {
            self.hubs_open = false;
        }
        let preview = self.preview().is_some();
        if preview != self.visit.preview {
            self.visit.preview = preview;
            self.reset_sampler((!preview).then_some(self.position.unwrap_or(Position::Tail)));
            self.cursor = None;
            self.diff = None;
            self.child = None;
            if !preview {
                self.visit.jump = None;
            }
        }
        let Some(topic) = self
            .open
            .as_ref()
            .and_then(|k| self.client.unread().topic(self.selected?, &k.session))
        else {
            self.visit = Visit::default();
            return;
        };
        if self
            .visit
            .boundary
            .is_some_and(|(file, _)| file != topic.generation)
        {
            self.visit.boundary = None;
            self.visit.jump = None;
            self.visit.failed = false;
            self.scroll.reading.pause();
        }
        if self.route == Route::Session
            && let Some(topic) = self.open_topic()
        {
            let (generation, first) = (topic.generation, topic.first);
            if let Some(first) = first {
                self.visit.boundary.get_or_insert((generation, first));
            }
            if self.visit.jump.is_some_and(|(id, _)| Some(id) != first) {
                self.visit.failed = true;
                self.visit.jump = None;
            }
        }
        if matches!(self.preview(), Some(Preview::Failed(_))) {
            self.visit.jump = None;
        }
        tx.wake_after(Duration::ZERO);
    }

    pub(crate) fn jump_unread(&mut self, tx: &mut Tx) {
        let Some(key) = self.open.clone() else { return };
        let Some(topic) = self.open_topic() else {
            return;
        };
        let generation = topic.generation;
        let position = self.sample_position();
        let Some(first) = self.client.jump_unread(&key) else {
            return;
        };
        if self.preview().is_some()
            && let Some(position) = position
        {
            self.position = Some(position);
        }
        self.scroll.pending = None;
        self.scroll.seen = None;
        self.scroll.reading.pause();
        self.refresh_rows(tx);
        self.sync_attachments(tx);
        self.visit.boundary = Some((generation, first));
        self.visit.jump = Some((first, 0));
        tx.instant();
        self.visit.failed = false;
        keys::focus(self, Region::Feed, tx);
        self.wake(tx);
    }

    pub(crate) fn return_to_feed(&mut self, tx: &mut Tx) {
        self.client.cancel_preview();
        self.visit.jump = None;
        self.visit.failed = false;
        self.refresh_rows(tx);
        self.sync_attachments(tx);
        keys::focus(self, Region::Feed, tx);
    }

    pub(super) fn revealing(&self) -> bool {
        self.visit.jump.is_some() || self.visit.failed
    }

    /// Reveal exactly the requested answer. Never fall back to the tail or
    /// a neighbour if it disappeared between the request and layout.
    pub(super) fn reveal(&mut self, tx: &mut Tx) -> bool {
        let Some((id, attempt)) = self.visit.jump else {
            return false;
        };
        if matches!(self.preview(), Some(Preview::Loading)) {
            return false;
        }
        let target = (0..self.rows.len()).find(|&i| self.answer_id(i) == Some(id));
        if let Some(i) = target
            && attempt < 16
        {
            let key = &self.row_keys[i];
            if attempt == 0 || attempt == 8 {
                tx.scroll_into_view_in(keys::FEED, key.clone());
            } else if let (Some(pos), Some([_, y, _, h])) =
                (self.scroll.pos.get(), self.body_rect(i, id))
            {
                let [_, top, _, height] = self.drawn_viewport().get();
                // Leave the separator and card inset above the body.
                let target = (pos.offset[1] + y - top - 32.).clamp(0., pos.max[1]);
                if (target - pos.offset[1]).abs() > 0.75 {
                    tx.scroll_to_instant(keys::FEED, 0., target);
                } else if h > 0. && y >= top - 0.5 && y < top + height {
                    self.visit.jump = None;
                    tx.wake_after(Duration::ZERO);
                    return false;
                }
            }
            self.visit.jump = Some((id, attempt + 1));
            tx.wake_after(Duration::from_millis(16));
            return false;
        }
        self.visit.jump = None;
        self.visit.failed = true;
        true
    }

    /// The handler owns the measurement. Dropping the virtual element
    /// invalidates its weak entry even when no final callback is delivered.
    /// `drawn_rect_into` also tracks glides between layout notifications.
    pub(crate) fn measure_answer(&self, i: usize, body: rune::El) -> rune::El {
        let Some(id) = self.answer_id(i) else {
            return body;
        };
        let Some(stamp) = self.open.as_ref().and_then(|k| self.client.read_window(k)) else {
            return body;
        };
        let rect = Rc::new(Live::new([0.; 4]));
        self.scroll.reading.mounted.borrow_mut().insert(
            i,
            Body {
                id,
                stamp,
                rect: Rc::downgrade(&rect),
            },
        );
        body.key(format!("answer-{}-{}", self.scroll.mount, self.row_keys[i]))
            .drawn_rect_into(&rect)
            .on_drawn_layout_tx(move |_: &mut State, _, tx| {
                let _keep_alive = &rect;
                tx.wake_after(Duration::ZERO);
                tx.live_only();
            })
    }

    fn body_rect(&self, i: usize, id: AnswerId) -> Option<Rect> {
        let mounted = self.scroll.reading.mounted.borrow();
        let body = mounted.get(&i)?;
        if body.id != id || self.client.read_window(self.open.as_ref()?) != Some(body.stamp) {
            return None;
        }
        Some(body.rect.upgrade()?.get())
    }

    fn can_read(&self, tx: &Tx) -> bool {
        self.window_focused
            && tx.window_visible()
            && self.route == Route::Session
            && !self.join_screen()
            && !self.confirm_forget
            && !self.palette.is_open()
            && !self.details_open
            && !self.hubs_open
            && !self.revealing()
            && self.scroll.pending.is_none()
            && self.open_topic().is_some()
            && ((tx.focus_within(keys::FEED) && !tx.focus_within("child-report"))
                || (tx.focused() == Some(keys::COMPOSER) && self.composer_session().is_some()))
    }

    pub(super) fn sample_answers(&mut self, t: f64, busy: bool, tx: &mut Tx) {
        self.scroll
            .reading
            .mounted
            .get_mut()
            .retain(|_, body| body.rect.strong_count() > 0);
        if busy || !self.can_read(tx) || !document_active() {
            self.scroll.reading.pause();
            return;
        }
        let Some(key) = self.open.as_ref() else {
            return;
        };
        let Some(stamp) = self.client.read_window(key) else {
            self.scroll.reading.pause();
            return;
        };
        let viewport = self.drawn_viewport().get();
        if self.scroll.viewport.is_none_or(|layout| {
            layout
                .iter()
                .zip(viewport)
                .any(|(a, b)| (a - b).abs() > 0.5)
        }) {
            self.scroll.reading.pause();
            return;
        }
        // A poll can run twice before a commit. Require a later frame after
        // focus/restore or a new window, even if the rectangles didn't move.
        if !matches!(self.scroll.reading.armed,Some((prev,_)) if prev==stamp) {
            self.scroll.reading.armed = Some((stamp, t));
            tx.wake_after(Duration::from_millis(16));
            return;
        }
        if self.scroll.reading.armed.is_some_and(|(_, at)| t <= at) {
            return;
        }
        let mut bodies: Vec<_> = self
            .scroll
            .reading
            .mounted
            .borrow()
            .iter()
            .filter_map(|(&i, body)| {
                if body.stamp != stamp || self.answer_id(i) != Some(body.id) {
                    return None;
                }
                Some((body.id, body.rect.upgrade()?.get()))
            })
            .collect();
        // Finish a tall body before tracking the beginning of the next one.
        bodies.sort_unstable_by_key(|(id, _)| *id);
        let ids: Vec<_> = bodies
            .into_iter()
            .filter_map(|(id, rect)| self.scroll.reading.covers(id, rect, viewport).then_some(id))
            .collect();
        if !ids.is_empty() && document_active() {
            self.client.viewed(key, stamp, &ids);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn document_active() -> bool {
    true
}

#[cfg(target_arch = "wasm32")]
fn document_active() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_some_and(|doc| !doc.hidden() && doc.has_focus().unwrap_or(false))
}
