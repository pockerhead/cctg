//! Bounded projection of native thread items. The live cursor is local to
//! this adapter instance. Rejoining a saved conversation hydrates history
//! separately and never posts old messages into a newly shared topic.

use std::collections::{BTreeMap, VecDeque};

use serde_json::Value;
use transcript::{Detail, Item, ItemBody, ItemPage, NoticeKind, Origin, PageAt};

use super::{items, limit};
use crate::wire::{
    AgentMsg, SessionAnswer, SessionAsk, SpawnCall, SpawnLink, StreamItem, StreamLine,
    TranscriptView,
};
use crate::{reads, tail};

const CACHE_BYTES: usize = 16 << 20;
const MAX_ROWS: usize = 16_384;

#[derive(Default)]
pub(super) struct Journal {
    rows: VecDeque<Row>,
    bytes: usize,
    end: u64,
    pub title: Option<String>,
    pub calls: VecDeque<(SpawnCall, SpawnLink)>,
}

struct Row {
    item: Option<Item>,
    stream: Option<StreamItem>,
    bytes: usize,
}

impl Journal {
    pub fn record(&mut self, body: ItemBody, stream: Option<StreamItem>) {
        self.push(Some(body), stream);
    }

    pub fn turn_end(&mut self) {
        self.push(None, Some(StreamItem::TurnEnd));
    }

    pub fn notice(&mut self, text: &str, kind: NoticeKind) {
        let text = limit(text, tail::MAX_ITEM_TEXT);
        self.record(
            ItemBody::Notice {
                kind,
                text: text.clone(),
            },
            Some(StreamItem::Note { text }),
        );
    }

    fn push(&mut self, body: Option<ItemBody>, stream: Option<StreamItem>) {
        let item = body.map(|body| Item {
            offset: self.end,
            index: 0,
            at: None,
            body,
        });
        let bytes = serde_json::to_vec(&(&item, &stream)).map_or(0, |v| v.len());
        self.rows.push_back(Row {
            item,
            stream,
            bytes,
        });
        self.end += 1;
        self.bytes += bytes;
        while self.bytes > CACHE_BYTES || self.rows.len() > MAX_ROWS {
            let Some(row) = self.rows.pop_front() else {
                break;
            };
            self.bytes -= row.bytes;
        }
    }

    pub fn remember_spawn(&mut self, id: &str, agent: &str, name: &str) {
        if self.calls.iter().any(|(_, link)| link.agent_id == agent) {
            return;
        }
        if self.calls.len() == 128 {
            self.calls.pop_front();
        }
        self.calls.push_back((
            SpawnCall {
                id: id.into(),
                subagent_type: Some(name.into()),
                description: None,
            },
            SpawnLink {
                tool_use_id: id.into(),
                agent_id: agent.into(),
            },
        ));
    }

    pub fn chunk(&self, session_id: String, from: Option<u64>) -> AgentMsg {
        let from = from.unwrap_or(self.end);
        let mut to = from;
        let mut lines = Vec::new();
        let mut bytes = 0;
        let base = self.end - self.rows.len() as u64;
        if from < base {
            // Advance over evicted history once, preserving the hub's
            // delivery barrier and making the gap visible.
            lines.push(StreamLine {
                end: base,
                items: vec![StreamItem::Note {
                    text: "Часть истории доступна через /full.".into(),
                }],
            });
            to = base;
        }
        for row in self.rows.iter().skip(from.saturating_sub(base) as usize) {
            if let Some(item) = &row.stream {
                let size = serde_json::to_vec(item).map_or(0, |v| v.len());
                if !lines.is_empty()
                    && (lines.len() == tail::MAX_CHUNK_LINES || bytes + size > tail::MAX_CHUNK_TEXT)
                {
                    break;
                }
                lines.push(StreamLine {
                    end: to + 1,
                    items: vec![item.clone()],
                });
                bytes += size;
            }
            to += 1;
        }
        AgentMsg::TranscriptChunk {
            session_id,
            from,
            to,
            lines,
            missing: false,
            more: to < self.end,
            reset: from > self.end,
        }
    }

    fn page(&self, at: PageAt) -> ItemPage {
        let base = self.end - self.rows.len() as u64;
        let (point, backward) = match at {
            PageAt::Before { to } => (to.unwrap_or(self.end), true),
            PageAt::From { from } => (from, false),
            PageAt::Other => return ItemPage::default(),
        };
        let mut page = ItemPage {
            from: point,
            to: point,
            ..Default::default()
        };
        if point > self.end || (point != 0 && point < base) {
            page.reset = true;
            return page;
        }
        if !backward {
            page.to = point.max(base);
        }
        let mut bytes = 0;
        while if backward {
            page.from > base
        } else {
            page.to < self.end
        } {
            let i = if backward { page.from - 1 } else { page.to };
            let row = &self.rows[(i - base) as usize];
            if !page.items.is_empty()
                && (bytes + row.bytes > tail::MAX_PAGE_BYTES
                    || page.items.len() == tail::MAX_CHUNK_ITEMS)
            {
                page.more = true;
                break;
            }
            if let Some(item) = &row.item {
                bytes += row.bytes;
                page.items.push(item.clone());
            }
            if backward {
                page.from -= 1;
            } else {
                page.to += 1;
            }
        }
        if backward {
            page.items.reverse();
        }
        page
    }

    pub fn render(&self, view: TranscriptView, count: u32) -> Vec<SessionAnswer> {
        let n = count.clamp(1, 100) as usize;
        let start = self
            .rows
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, row)| {
                matches!(
                    row.item.as_ref().map(|item| &item.body),
                    Some(ItemBody::UserMessage { .. })
                )
            })
            .nth(n - 1)
            .map_or(0, |(at, _)| at);
        let items: Vec<_> = self
            .rows
            .iter()
            .skip(start)
            .filter_map(|row| row.item.clone())
            .collect();
        let detail = match view {
            TranscriptView::Brief => Detail::Brief,
            TranscriptView::Full => Detail::Full,
        };
        reads::pieces(&transcript::rows_text(&transcript::item_rows(
            &items, detail,
        )))
    }

    pub fn child(&self) -> Option<String> {
        let items: Vec<_> = self
            .rows
            .iter()
            .filter_map(|row| row.item.clone())
            .collect();
        match transcript::child_body(&items) {
            transcript::ChildBody::Report(text)
            | transcript::ChildBody::Brief {
                text,
                finished: true,
            } => Some(text),
            _ => None,
        }
    }

    pub fn read(&self, ask: SessionAsk) -> Vec<SessionAnswer> {
        let answer = match ask {
            SessionAsk::Render { view, prompts } => return self.render(view, prompts),
            SessionAsk::Title { .. } => SessionAnswer::Title {
                title: self.title.clone(),
                scanned: self.end,
            },
            SessionAsk::Calls { .. } => SessionAnswer::Calls {
                offset: self.end,
                calls: self.calls.iter().map(|(call, _)| call.clone()).collect(),
                links: self.calls.iter().map(|(_, link)| link.clone()).collect(),
                more: false,
            },
            SessionAsk::Items { from } => SessionAnswer::Items(self.page(PageAt::From { from })),
            SessionAsk::ItemsAt { agent_id: None, at } if at != PageAt::Other => {
                SessionAnswer::Items(self.page(at))
            }
            SessionAsk::Subagent { last, header, .. } => {
                let Some(last) = last else {
                    return vec![SessionAnswer::Missing];
                };
                return reads::pieces(&format!("{}\n{last}", header.unwrap_or_default()));
            }
            _ => SessionAnswer::Unsupported,
        };
        vec![answer]
    }

    /// The app-server returns turns newest first, items in chronological order.
    pub fn history(turns: &[Value]) -> Self {
        let mut history = Self::default();
        for turn in turns.iter().rev() {
            if let Some(items) = turn["items"].as_array() {
                for item in items {
                    for body in items::project(item, item["status"] != "inProgress") {
                        history.record(body, None);
                    }
                }
            }
        }
        history
    }
}

pub(super) fn receipt(meta: &BTreeMap<String, String>, turn: &str) -> Option<StreamItem> {
    Some(StreamItem::Channel {
        message_id: meta.get("message_id")?.parse().ok()?,
        private: meta.get("place").is_some_and(|place| place == "private"),
        prompt_id: Some(turn.to_owned()),
        thread_id: meta.get("thread_id").and_then(|id| id.parse().ok()),
    })
}

/// A native clientId identifies the actual submitted item. Never recover
/// Telegram metadata by searching the text of a local prompt.
pub(super) fn user_event(
    body: &mut ItemBody,
    meta: Option<&BTreeMap<String, String>>,
    turn: &str,
) -> Option<StreamItem> {
    let ItemBody::UserMessage { text, origin, echo } = body else {
        return None;
    };
    if let Some(meta) = meta {
        *origin = Origin::Channel;
        echo.clone_from(&meta.get("echo_id").cloned());
        if let Some(receipt) = receipt(meta, turn) {
            return Some(receipt);
        }
        if echo.is_none() {
            return None;
        }
    }
    Some(StreamItem::Prompt {
        text: limit(text, tail::MAX_ITEM_TEXT),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_is_readable_without_streaming_it_into_a_new_view() {
        let mut log = Journal::history(&[json!({"items":[
            {"type":"userMessage","id":"u","content":[{"type":"text","text":"old"}]},
            {"type":"agentMessage","id":"a","text":"done","phase":"final_answer"}
        ]})]);
        log.notice("only new", NoticeKind::Service);
        let AgentMsg::TranscriptChunk { lines, to, .. } = log.chunk("thread".into(), Some(0))
        else {
            panic!()
        };
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].end, to);
        let page = log.page(PageAt::Before { to: None });
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.items, log.page(PageAt::From { from: 0 }).items);
        assert!(log.page(PageAt::From { from: to + 1 }).reset);
        assert!(
            matches!(&log.render(TranscriptView::Brief, 1)[0], SessionAnswer::Text { text, .. }
            if text.contains("old") && text.contains("done"))
        );
    }

    #[test]
    fn an_echo_needs_provenance_not_just_identical_text() {
        let mut body = ItemBody::UserMessage {
            text: "test".into(),
            origin: Origin::Terminal,
            echo: None,
        };
        assert!(matches!(
            user_event(&mut body, None, "t"),
            Some(StreamItem::Prompt { .. })
        ));
        let meta = BTreeMap::from([
            ("message_id".into(), "45".into()),
            ("place".into(), "private".into()),
        ]);
        assert!(matches!(
            user_event(&mut body, Some(&meta), "t"),
            Some(StreamItem::Channel {
                private: true,
                message_id: 45,
                ..
            })
        ));
    }
}
