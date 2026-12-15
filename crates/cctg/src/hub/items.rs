//! Frontend item reads (TASK-102): what the frontend link (`hub::front`)
//! and the slots actor share about `read_items` and `watch`. Pure: the
//! limits of Resolved Q3, the ask the link hands to the actor, the sessions
//! some link watches, the counters of the limits and the rule a window
//! applies a page to its own cursor with ([`apply`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cctg_front::proto::ReadError;
use tokio::sync::oneshot;
use transcript::{ItemPage, PageAt};

use super::fleet::Viewer;

/// Resolved Q3: reads of one link in flight (window reads and watch catch-ups).
pub const MAX_LINK_READS: usize = 4;
/// Resolved Q3: watches of one link.
pub const MAX_WATCHES: usize = 16;
/// Resolved Q3: item reads in flight per agent conn (the agent's read queue
/// holds 8 and drops what does not fit).
pub const MAX_AGENT_ITEM_READS: usize = 2;
/// Resolved Q3: item reads waiting in the hub, all agents together.
pub const MAX_QUEUED_ITEM_READS: usize = 256;
/// Resolved Q3: live pages a link may be behind before it lags.
pub const LIVE_PAGES: usize = 16;

/// One page a link wants, for the slots actor. Answered once on `reply`.
pub struct ItemsAsk {
    pub session: String,
    /// A subagent of `session`.
    pub agent: Option<String>,
    pub at: PageAt,
    pub viewer: Viewer,
    /// A watch's catch-up: only a top-level session's own transcript.
    pub watch: bool,
    pub reply: oneshot::Sender<ItemsReply>,
}

/// The answer to an [`ItemsAsk`]; equal reads share one page.
#[derive(Debug, Clone)]
pub enum ItemsReply {
    Page(Arc<ItemPage>),
    Failed(ReadError),
}

/// Reads in flight with an equal key are one read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReadKey {
    /// The agent asked.
    pub conn: u64,
    pub session: String,
    pub agent: Option<String>,
    pub at: PageAt,
}

/// A pulse page of a watched session, for every link.
#[derive(Debug)]
pub struct LivePage {
    pub session: String,
    pub page: ItemPage,
}

/// Sessions some link watches, with how many watches each. `Debug` prints
/// only the count.
#[derive(Clone, Default)]
pub struct Watches(Arc<Mutex<HashMap<String, usize>>>);

impl std::fmt::Debug for Watches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0.lock().unwrap_or_else(PoisonError::into_inner).len();
        write!(f, "Watches({count})")
    }
}

impl Watches {
    /// One more watch of `session`, until the guard drops.
    pub fn watch(&self, session: &str) -> WatchGuard {
        *self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(session.to_owned())
            .or_default() += 1;
        WatchGuard {
            watches: self.clone(),
            session: session.to_owned(),
        }
    }

    pub fn is_watched(&self, session: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(session)
    }

    /// The sessions watched now.
    pub fn sessions(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}

/// One watch of a session; dropping it ends the watch.
pub struct WatchGuard {
    watches: Watches,
    session: String,
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        let mut watches = self
            .watches
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = watches.get_mut(&self.session) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                watches.remove(&self.session);
            }
        }
    }
}

/// How often each Resolved Q3 limit was hit, plus merged reads.
#[derive(Debug, Clone, Default)]
pub struct ItemCounters {
    /// [`MAX_LINK_READS`].
    pub link_busy: Arc<AtomicU64>,
    /// [`MAX_WATCHES`].
    pub watch_refused: Arc<AtomicU64>,
    /// [`MAX_AGENT_ITEM_READS`]: a read waited in the hub's queue.
    pub agent_queued: Arc<AtomicU64>,
    /// [`MAX_QUEUED_ITEM_READS`].
    pub queue_full: Arc<AtomicU64>,
    /// [`LIVE_PAGES`].
    pub lagged: Arc<AtomicU64>,
    /// A read joined an equal one.
    pub merged: Arc<AtomicU64>,
}

impl ItemCounters {
    /// `[link_busy, watch_refused, agent_queued, queue_full, lagged, merged]`.
    pub fn view(&self) -> [u64; 6] {
        [
            &self.link_busy,
            &self.watch_refused,
            &self.agent_queued,
            &self.queue_full,
            &self.lagged,
            &self.merged,
        ]
        .map(|counter| counter.load(Ordering::Relaxed))
    }

    pub fn hit(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Redacts private file paths from an items page projected to a frontend
/// (TASK-128): `send_file` (and `mcp__…__send_file`) calls hide their raw
/// arguments and raw title, including a cut one; a characteristic legacy
/// multi-file result line is rewritten to safe basenames. The underlying
/// transcript and Telegram projection are untouched.
pub fn redact_page(page: &mut transcript::ItemPage) {
    for item in &mut page.items {
        match &mut item.body {
            transcript::ItemBody::ToolCall {
                name,
                title,
                input,
                diffs,
                cut,
                ..
            } if is_send_file(name) => {
                *title = "send_file".to_owned();
                *input = serde_json::Value::String("[аргументы скрыты]".to_owned());
                diffs.clear();
                *cut = false;
            }
            transcript::ItemBody::ToolUpdate { output, .. } => {
                if let Some(redacted) = redact_legacy_send_file(output) {
                    *output = redacted;
                }
            }
            _ => {}
        }
    }
}

fn is_send_file(name: &str) -> bool {
    name == "send_file" || (name.starts_with("mcp__") && name.ends_with("__send_file"))
}

fn redact_legacy_send_file(output: &str) -> Option<String> {
    let mut lines = output.lines();
    let first = lines.next()?;
    if !first.contains("files sent to the Telegram topic of this session") {
        return None;
    }
    let mut out = first.to_owned();
    for line in lines {
        out.push('\n');
        if let Some(rest) = line.strip_prefix("- ")
            && let Some((path, result)) = rest.split_once(": ")
        {
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
            let clean: String = base
                .chars()
                .map(|c| if c.is_control() { '_' } else { c })
                .collect();
            let shown = if clean.trim_matches('.').is_empty() {
                "[файл]"
            } else {
                clean.as_str()
            };
            out.push_str(&format!("- {shown}: {result}"));
        } else {
            out.push_str(line);
        }
    }
    Some(out)
}

/// A session id as hooks name them, and as the agent accepts it: 1 to 64
/// bytes of `[A-Za-z0-9-]`.
pub fn plain_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// One watch of a link: its own cursor, never Telegram's.
pub struct Watch {
    /// The next byte the window has not got.
    pub cursor: u64,
    /// Answers of reads asked before a reset or a replaced watch carry
    /// another epoch and are dropped.
    pub epoch: u64,
    /// A catch-up read is in flight.
    pub reading: bool,
    /// Bytes past `cursor` are known to exist: catch up.
    pub gap: bool,
    /// The first catch-up came back: the session is visible to this link
    /// and live pages apply.
    pub confirmed: bool,
    _guard: WatchGuard,
}

impl Watch {
    pub fn new(cursor: u64, epoch: u64, guard: WatchGuard) -> Self {
        Self {
            cursor,
            epoch,
            reading: false,
            gap: true,
            confirmed: false,
            _guard: guard,
        }
    }
}

/// What a page does to a watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// Nothing new for the window.
    Skip,
    /// The page from the window's cursor on: send it.
    Forward(ItemPage),
    /// The page starts past the cursor: catch up.
    Gap,
    /// The log was replaced: send this empty `reset` page, read from 0.
    Reset(ItemPage),
}

/// Applies `page` to `watch`'s cursor: the cursor only moves forward, and
/// an item reaches the window once.
pub fn apply(watch: &mut Watch, page: &ItemPage) -> Applied {
    if page.reset {
        watch.cursor = 0;
        watch.gap = true;
        return Applied::Reset(ItemPage {
            reset: true,
            ..ItemPage::default()
        });
    }
    if page.missing || page.to <= watch.cursor {
        return Applied::Skip;
    }
    if page.from > watch.cursor {
        watch.gap = true;
        return Applied::Gap;
    }
    let from = watch.cursor;
    watch.cursor = page.to;
    Applied::Forward(ItemPage {
        from,
        to: page.to,
        items: page
            .items
            .iter()
            .filter(|item| item.offset >= from)
            .cloned()
            .collect(),
        more: false,
        reset: false,
        missing: false,
    })
}

#[cfg(test)]
mod tests {
    use transcript::{Item, ItemBody};

    use super::*;

    fn item(offset: u64) -> Item {
        Item {
            offset,
            index: 0,
            at: None,
            body: ItemBody::AgentText {
                text: "hi".into(),
                answer: None,
            },
        }
    }

    fn page(from: u64, to: u64, offsets: &[u64]) -> ItemPage {
        ItemPage {
            from,
            to,
            items: offsets.iter().copied().map(item).collect(),
            more: true,
            reset: false,
            missing: false,
        }
    }

    fn watch(cursor: u64) -> Watch {
        let mut watch = Watch::new(cursor, 1, Watches::default().watch("s"));
        watch.gap = false;
        watch
    }

    #[test]
    fn apply_skips_forwards_from_the_cursor_and_finds_gaps() {
        let mut at = watch(100);
        assert_eq!(apply(&mut at, &page(0, 100, &[0, 50])), Applied::Skip);
        let mut missing = page(100, 200, &[]);
        missing.missing = true;
        assert_eq!(apply(&mut at, &missing), Applied::Skip);
        assert_eq!(at.cursor, 100);

        // Items before the cursor were sent already.
        let Applied::Forward(sent) = apply(&mut at, &page(0, 200, &[0, 50, 100, 150])) else {
            panic!("forward");
        };
        assert_eq!((sent.from, sent.to, sent.more), (100, 200, false));
        let offsets: Vec<u64> = sent.items.iter().map(|item| item.offset).collect();
        assert_eq!(offsets, [100, 150]);
        assert_eq!(at.cursor, 200);

        // Exactly from the cursor.
        let Applied::Forward(sent) = apply(&mut at, &page(200, 300, &[200])) else {
            panic!("forward");
        };
        assert_eq!((sent.from, sent.to, sent.items.len()), (200, 300, 1));

        assert!(!at.gap);
        assert_eq!(apply(&mut at, &page(400, 500, &[400])), Applied::Gap);
        assert!(at.gap);
        assert_eq!(at.cursor, 300);
    }

    #[test]
    fn a_reset_starts_the_cursor_again() {
        let mut at = watch(300);
        let mut reset = page(0, 0, &[]);
        reset.reset = true;
        let Applied::Reset(sent) = apply(&mut at, &reset) else {
            panic!("reset");
        };
        assert!(sent.reset && sent.items.is_empty());
        assert_eq!((sent.from, sent.to), (0, 0));
        assert_eq!(at.cursor, 0);
        assert!(at.gap);
    }

    #[test]
    fn watches_count_their_guards() {
        let watches = Watches::default();
        let first = watches.watch("s");
        let second = watches.watch("s");
        assert!(watches.is_watched("s"));
        assert!(!watches.is_watched("t"));
        drop(first);
        assert!(watches.is_watched("s"));
        drop(second);
        assert!(!watches.is_watched("s"));
        assert_eq!(format!("{watches:?}"), "Watches(0)");
    }

    #[test]
    fn plain_session_ids() {
        assert!(plain_session_id("0a16e2e0-0000-4000-8000-000000000101"));
        assert!(plain_session_id(&"a".repeat(64)));
        assert!(!plain_session_id(&"a".repeat(65)));
        assert!(!plain_session_id(""));
        assert!(!plain_session_id("a/b"));
        assert!(!plain_session_id("a_b"));
    }

    #[test]
    fn counters_view_in_order() {
        let counters = ItemCounters::default();
        ItemCounters::hit(&counters.queue_full);
        ItemCounters::hit(&counters.merged);
        ItemCounters::hit(&counters.merged);
        assert_eq!(counters.view(), [0, 0, 0, 1, 0, 2]);
    }
}

#[cfg(test)]
mod redact_tests {
    use super::*;
    use transcript::{Item, ItemBody, ItemPage, ToolKind};

    fn wrap(body: ItemBody) -> Item {
        Item {
            offset: 0,
            index: 0,
            at: None,
            body,
        }
    }

    #[test]
    fn send_file_calls_lose_their_paths_and_title_but_other_calls_do_not() {
        let mut page = ItemPage {
            items: vec![
                wrap(ItemBody::ToolCall {
                    id: "t1".into(),
                    name: "mcp__cctg__send_file".into(),
                    kind: ToolKind::Other,
                    title: "/home/secret/report.md".into(),
                    input: serde_json::json!({"path": "/home/secret/report.md"}),
                    diffs: vec![],
                    cut: true,
                }),
                wrap(ItemBody::ToolCall {
                    id: "t2".into(),
                    name: "Read".into(),
                    kind: ToolKind::Read,
                    title: "Read: /tmp/x".into(),
                    input: serde_json::json!({"file_path": "/tmp/x"}),
                    diffs: vec![],
                    cut: false,
                }),
                wrap(ItemBody::ToolUpdate {
                    id: "t1".into(),
                    failed: false,
                    output: "2 of 3 files sent to the Telegram topic of this session:\n- /home/secret/a.md: sent\n- /home/secret/b.md: not sent: Busy".into(),
                    child: None,
                    cut: false,
                }),
            ],
            ..ItemPage::default()
        };
        redact_page(&mut page);
        let ItemBody::ToolCall {
            title, input, cut, ..
        } = &page.items[0].body
        else {
            panic!()
        };
        assert_eq!(title, "send_file");
        assert!(!input.to_string().contains("/home/secret"));
        assert!(!cut);
        assert!(
            matches!(&page.items[1].body, ItemBody::ToolCall { title, .. } if title == "Read: /tmp/x")
        );
        let ItemBody::ToolUpdate { output, .. } = &page.items[2].body else {
            panic!()
        };
        assert!(!output.contains("/home/secret"), "{output}");
        assert!(output.contains("- a.md: sent"), "{output}");
        assert!(output.contains("- b.md: not sent: Busy"), "{output}");
    }
}
