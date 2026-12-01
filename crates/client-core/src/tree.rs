use std::collections::BTreeMap;

use crate::Fleet;
use crate::protocol_fleet::{Child, ChildKind, Domain, InteractionState, SessionKind, SlotPhase};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub name: String,
    pub folders: Vec<Folder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub slots: Vec<SlotNode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotNode {
    pub slot: u32,
    pub ordinal: u32,
    pub state: SlotPhase,
    pub session: Option<String>,
    pub children: Vec<Child>,
    pub waiting: bool,
    pub busy: bool,
    pub title: String,
    /// The slot's fleet domain (TASK-112); `None` from a hub that does not
    /// group.
    pub domain: Option<Domain>,
}

pub(crate) fn tree(fleet: &Fleet) -> Vec<Host> {
    let mut hosts = BTreeMap::<&str, BTreeMap<&str, Vec<SlotNode>>>::new();
    for slot in fleet.slots.values() {
        let session = slot
            .current_session
            .as_ref()
            .and_then(|id| fleet.sessions.get(id));
        if session.is_some_and(|s| matches!(s.kind, SessionKind::Nested { .. })) {
            continue;
        }
        let mut children = session.map_or_else(Vec::new, |s| s.children.clone());
        if let Some(parent) = session {
            for nested in fleet.sessions.values() {
                if matches!(&nested.kind, SessionKind::Nested { parent: Some(id) } if id == &parent.id)
                    && !children
                        .iter()
                        .any(|child| child.kind == ChildKind::Nested && child.id == nested.id)
                {
                    children.push(Child {
                        id: nested.id.clone(),
                        kind: ChildKind::Nested,
                        label: short_id(&nested.id).to_owned(),
                        running: !nested.ended,
                    });
                }
            }
        }
        let waiting = session.is_some_and(|s| {
            s.waiting
                || fleet.interactions.values().any(|i| {
                    i.state == InteractionState::Open
                        && (i.session == s.id || children.iter().any(|c| c.id == i.session))
                })
        });
        let busy = !waiting && session.is_some_and(|s| s.turn || !s.running.is_empty());
        let mut title = format!("[{}] {}", one_line(&slot.host), one_line(&slot.folder));
        if slot.ordinal > 1 {
            title.push_str(&format!(" #{}", slot.ordinal));
        }
        if let Some(id) = &slot.current_session {
            let label = one_line(
                session
                    .and_then(|s| s.title.as_deref())
                    .unwrap_or_else(|| short_id(id)),
            );
            if !label.is_empty() {
                title.push_str(" · ");
                title.push_str(&label);
            }
        }
        hosts
            .entry(&slot.host)
            .or_default()
            .entry(&slot.folder)
            .or_default()
            .push(SlotNode {
                slot: slot.slot,
                ordinal: slot.ordinal,
                state: slot.state.clone(),
                session: slot.current_session.clone(),
                children,
                waiting,
                busy,
                title,
                domain: slot.domain.clone(),
            });
    }
    hosts
        .into_iter()
        .map(|(host, folders)| Host {
            name: host.to_owned(),
            folders: folders
                .into_iter()
                .map(|(folder, mut slots)| {
                    slots.sort_by_key(|s| s.ordinal);
                    Folder {
                        name: folder.to_owned(),
                        slots,
                    }
                })
                .collect(),
        })
        .collect()
}

fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
