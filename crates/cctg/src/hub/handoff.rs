//! Bounded handoff from ordered preparation to independent chat delivery.
//! Each item carries the same credit through local waiting, Telegram and
//! completion. There is one running future per nonempty lane, none on overflow.
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;

use serde_json::Value;
use tokio::{sync::mpsc, task::JoinSet};

use super::answers::pool::{Lane, Pool, Ticket};
use super::api::Document;
use super::chat::Chat;
use super::roster::Input;
use super::scheduler::Op;
use super::updates::Inbound;

fn string(s: &Option<String>) -> usize {
    s.as_ref().map_or(0, String::capacity)
}

// Include the tree, keys and container slack, not only the wire length.
fn markup(v: &Value) -> usize {
    match v {
        Value::Array(a) => a.capacity() * size_of::<Value>() + a.iter().map(markup).sum::<usize>(),
        Value::Object(o) => o.iter().map(|(k, v)| 256 + k.capacity() + markup(v)).sum(),
        Value::String(s) => s.capacity(),
        _ => 0,
    }
}

fn document(d: &Document, shared: bool) -> usize {
    d.file_name.capacity() + string(&d.caption) + if shared { 0 } else { d.bytes.len() }
}

/// Retained alternatives (including a private retry), merge/clone space and
/// JSON Value + escaped request bytes. Uploaded file backing and multipart
/// staging have their own reservations and must not be reissued here.
pub(super) fn weight(op: &Op, shared: bool) -> (usize, usize) {
    let mut parts = 1;
    let mut files = 0;
    let mut keyboard = 0;
    let payload = match op {
        Op::Send {
            text, html, rich, ..
        }
        | Op::Stream {
            text, html, rich, ..
        } => {
            if let Op::Send {
                reply_markup: Some(v),
                ..
            } = op
            {
                keyboard = markup(v);
            }
            let mut size = text.capacity() + string(html);
            if let Some(r) = rich {
                parts += r.before.len();
                size += string(&r.markdown)
                    + r.before.capacity() * size_of::<(String, String)>()
                    + r.before
                        .iter()
                        .map(|(t, h)| t.capacity() + h.capacity())
                        .sum::<usize>();
                if let Some(d) = &r.file {
                    files += document(d, shared);
                }
            }
            size
        }
        Op::Edit {
            text, reply_markup, ..
        } => {
            keyboard = reply_markup.as_ref().map_or(0, markup);
            text.capacity()
        }
        Op::SendPhoto { document: d, .. } | Op::SendDocument { document: d, .. } => {
            files = document(d, shared);
            0
        }
        Op::SendAlbum { items, .. } => {
            parts = items.len().max(1);
            files = items.capacity() * size_of::<Document>()
                + items.iter().map(|d| document(d, shared)).sum::<usize>();
            0
        }
        Op::AnswerCallback { query_id, text } => query_id.capacity() + string(text),
        Op::CreateTopic {
            name,
            icon_custom_emoji_id,
            ..
        } => name.capacity() + string(icon_custom_emoji_id),
        Op::EditTopic {
            name,
            icon_custom_emoji_id,
            ..
        } => string(name) + string(icon_custom_emoji_id),
        Op::React { emoji, .. } => emoji.capacity(),
        Op::Delete { .. } | Op::Unpin { .. } | Op::Pin { .. } | Op::DeleteTopic { .. } => 0,
    };
    (parts, 3072 + files + 16 * payload + 6 * keyboard)
}

pub(super) trait Request {
    fn footprint(&mut self) -> (Lane, usize);
}

impl Request for Inbound {
    fn footprint(&mut self) -> (Lane, usize) {
        // Already classified as an ordinary command. Do not retain media,
        // quotes or author metadata unused by either worker.
        self.media = None;
        self.quote = None;
        self.from_name = None;
        self.author = None;
        (
            Lane::Background(self.chat),
            2048 + string(&self.text) + string(&self.display_name),
        )
    }
}

impl Request for Input {
    fn footprint(&mut self) -> (Lane, usize) {
        match self {
            Input::Command(c) => c.footprint(),
            Input::Press(p) => (
                Lane::Interactive(p.chat.unwrap_or(Chat::Private(p.sender))),
                2048 + p.query_id.capacity()
                    + string(&p.data)
                    + string(&p.from_name)
                    + string(&p.display_name),
            ),
            Input::Join(owner) => (Lane::Background(Chat::Private(*owner)), 2048),
            Input::JoinFrontend { owner, name } => {
                (Lane::Background(Chat::Private(*owner)), 2048 + string(name))
            }
        }
    }
}

#[derive(Debug)]
pub struct Sender<T>(Pool, mpsc::Sender<(T, Ticket)>);

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), self.1.clone())
    }
}

pub(super) trait Sink<T> {
    fn send(&self, item: T) -> Result<(), ()>;
}

impl<T: Request> Sink<T> for Sender<T> {
    fn send(&self, mut item: T) -> Result<(), ()> {
        let (lane, bytes) = item.footprint();
        let ticket = self.0.ticket(lane, 1, bytes).map_err(|_| ())?;
        self.1.try_send((item, ticket)).map_err(|_| ())
    }
}

#[cfg(test)]
impl<T> Sink<T> for mpsc::UnboundedSender<T> {
    fn send(&self, item: T) -> Result<(), ()> {
        self.send(item).map_err(|_| ())
    }
}

pub(super) enum Inbox<T> {
    Charged(mpsc::Receiver<(T, Ticket)>),
    Legacy(mpsc::UnboundedReceiver<T>),
}

pub(super) fn channel<T>(pool: Pool) -> (Sender<T>, Inbox<T>) {
    let (tx, rx) = mpsc::channel(super::slots::MAX_QUEUED_MESSAGES);
    (Sender(pool, tx), Inbox::Charged(rx))
}

impl<T: Request> Inbox<T> {
    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<T, mpsc::error::TryRecvError> {
        match self {
            Self::Charged(rx) => rx.try_recv().map(|(item, _)| item),
            Self::Legacy(rx) => rx.try_recv(),
        }
    }

    pub async fn recv(&mut self, pool: &Pool) -> Option<(T, Ticket)> {
        match self {
            Self::Charged(rx) => rx.recv().await,
            Self::Legacy(rx) => loop {
                let mut item = rx.recv().await?;
                let (lane, bytes) = item.footprint();
                if let Ok(ticket) = pool.ticket(lane, 1, bytes) {
                    return Some((item, ticket));
                }
                tracing::warn!("command backlog full");
            },
        }
    }
}

type Job<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub(super) struct Handoff<T: 'static> {
    lanes: HashMap<Option<Chat>, VecDeque<Job<T>>>,
    running: JoinSet<(Option<Chat>, T)>,
}

impl<T: Send + 'static> Handoff<T> {
    pub fn new() -> Self {
        Self {
            lanes: HashMap::new(),
            running: JoinSet::new(),
        }
    }
    pub fn idle(&self) -> bool {
        self.running.is_empty()
    }

    pub fn push(&mut self, chat: Option<Chat>, work: impl Future<Output = T> + Send + 'static) {
        if let Some(q) = self.lanes.get_mut(&chat) {
            q.push_back(Box::pin(work));
        } else {
            self.lanes.insert(chat, VecDeque::new());
            self.running.spawn(async move { (chat, work.await) });
        }
    }

    pub async fn next(&mut self) -> T {
        let (chat, result) = self
            .running
            .join_next()
            .await
            .expect("nonempty")
            .expect("delivery task");
        if let Some(job) = self.lanes.get_mut(&chat).expect("active").pop_front() {
            self.running.spawn(async move { (chat, job.await) });
        } else {
            self.lanes.remove(&chat);
        }
        result
    }
}
