use super::{
    Layout, Tokens, button,
    fleet::{self, Count, Filter, Status},
};
use crate::{
    keys,
    state::{Route, State},
};
use cctg_client_core::{
    FeedKey, SlotNode,
    protocol_fleet::{Child, ChildKind},
};
use rune::{El, ScrollSpec, col, el, row, text, text_input, tok::type_};
use rune_kit::ScrollBar;

pub(crate) enum Entry<'a> {
    Slot(&'a SlotNode, Status),
    Child(&'a SlotNode, &'a Child),
    /// The «Завершённые (N)» expander of a slot's finished children
    /// (TASK-112); `usize` is their count.
    Finished(&'a SlotNode, usize),
}

impl Entry<'_> {
    pub fn key(&self, route: Route) -> String {
        let key = match self {
            Self::Slot(slot, _) => keys::slot_key(slot.slot),
            Self::Child(slot, child) => {
                format!("child-{}-{:?}-{}", slot.slot, child.kind, child.id)
            }
            Self::Finished(slot, _) => format!("finished-{}", slot.slot),
        };
        if route == Route::Fleet {
            key
        } else {
            format!("sidebar-{key}")
        }
    }

    pub fn parent(&self) -> u32 {
        match self {
            Self::Slot(slot, _) | Self::Child(slot, _) | Self::Finished(slot, _) => slot.slot,
        }
    }
}

pub fn child_key(slot: &SlotNode, child: &Child) -> Option<FeedKey> {
    Some(match child.kind {
        ChildKind::Subagent => FeedKey {
            session: slot.session.clone()?,
            agent: Some(child.id.clone()),
        },
        ChildKind::Nested => FeedKey {
            session: child.id.clone(),
            agent: None,
        },
    })
}

fn child_label(child: &Child) -> String {
    match child.kind {
        ChildKind::Subagent => format!("↳ {}", child.label),
        ChildKind::Nested => format!("⇣ nested {}", child.id.chars().take(8).collect::<String>()),
    }
}

/// The sidebar's effective hub scope (TASK-113): the saved selection on the
/// Session route, widened to all hubs by a nonempty search; the Fleet
/// dashboard is never scoped.
fn sidebar_scope(s: &State) -> Option<&str> {
    if s.route != Route::Session || !fleet::normalized(&s.search.text).is_empty() {
        return None;
    }
    s.sidebar_domain.as_deref()
}

/// Every entry of the current filter and search, collapsed domains
/// included (section headers need their counts).
fn all_entries(s: &State) -> Vec<Entry<'_>> {
    let query = fleet::normalized(&s.search.text);
    let scope = sidebar_scope(s);
    let mut entries = Vec::new();
    for card in fleet::cards(s)
        .into_iter()
        .filter(|card| s.filter.includes(card.status))
    {
        let slot = card.slot;
        // The hub predicate goes before the child logic so children follow
        // their parent; domain-less slots show under All/search only.
        if scope.is_some_and(|key| {
            slot.domain
                .as_ref()
                .is_none_or(|domain| domain.key.as_str() != key)
        }) {
            continue;
        }
        let root_matches = query.is_empty()
            || [
                slot.title.as_str(),
                card.host,
                card.folder,
                &slot.ordinal.to_string(),
                &format!("#{}", slot.ordinal),
            ]
            .into_iter()
            .any(|label| fleet::normalized(label).contains(&query));
        let matches_child = |c: &Child| {
            !query.is_empty()
                && (fleet::normalized(&c.label).contains(&query)
                    || fleet::normalized(&child_label(c)).contains(&query))
        };
        if !root_matches && !slot.children.iter().any(matches_child) {
            continue;
        }
        entries.push(Entry::Slot(slot, card.status));
        // Running children as today; finished ones under a collapsed-by
        // default expander (TASK-112). A search sees every match flat.
        let shown =
            |c: &&Child| matches_child(c) || root_matches && s.expanded.contains(&slot.slot);
        entries.extend(
            slot.children
                .iter()
                .filter(shown)
                .filter(|c| c.running)
                .map(|child| Entry::Child(slot, child)),
        );
        let finished: Vec<_> = slot
            .children
            .iter()
            .filter(shown)
            .filter(|c| !c.running)
            .collect();
        if !finished.is_empty() {
            let open = !query.is_empty()
                || slot
                    .session
                    .as_ref()
                    .is_some_and(|id| s.children_open.contains(id));
            // A search renders flat: matches show without the expander.
            if query.is_empty() {
                entries.push(Entry::Finished(slot, finished.len()));
            }
            if open {
                entries.extend(finished.into_iter().map(|child| Entry::Child(slot, child)));
            }
        }
    }
    entries
}

/// The visible entries: on the fleet route with no search, a collapsed
/// domain's slots and children are hidden (and so leave the keyboard
/// navigation, which walks this iterator).
pub fn entries(s: &State) -> impl Iterator<Item = Entry<'_>> {
    let collapse = s.route == Route::Fleet && fleet::normalized(&s.search.text).is_empty();
    all_entries(s).into_iter().filter(move |entry| {
        let slot = match entry {
            Entry::Slot(slot, _) | Entry::Child(slot, _) | Entry::Finished(slot, _) => slot,
        };
        !collapse
            || slot
                .domain
                .as_ref()
                .is_none_or(|domain| !s.collapsed_domains.contains(&domain.key))
    })
}

/// One fleet domain's slice of the dashboard (TASK-112).
struct DomainSection<'a> {
    key: String,
    title: Option<String>,
    slots: usize,
    entries: Vec<Entry<'a>>,
}

/// The fleet grouped by domain: `None` renders flat — outside the fleet
/// route, while searching, or when no slot carries a domain (a legacy
/// hub). Sections are ordered by title, the private one (no title) last.
fn domain_sections(s: &State) -> Option<Vec<DomainSection<'_>>> {
    if s.route != Route::Fleet || !fleet::normalized(&s.search.text).is_empty() {
        return None;
    }
    let all = all_entries(s);
    if !all
        .iter()
        .any(|entry| matches!(entry, Entry::Slot(slot, _) if slot.domain.is_some()))
    {
        return None;
    }
    // Entries arrive in status order, so one domain's slots are not
    // adjacent: group by key, entries keeping their incoming order.
    let mut sections: Vec<DomainSection<'_>> = Vec::new();
    let mut open: Option<usize> = None;
    for entry in all {
        let Entry::Slot(slot, _) = &entry else {
            // A child belongs to its slot's section.
            if let Some(at) = open {
                sections[at].entries.push(entry);
            }
            continue;
        };
        let (key, title) = slot
            .domain
            .as_ref()
            .map_or((String::new(), None), |domain| {
                (domain.key.clone(), domain.title.clone())
            });
        let at = match sections.iter().position(|section| section.key == key) {
            Some(at) => at,
            None => {
                sections.push(DomainSection {
                    key,
                    title,
                    slots: 0,
                    entries: Vec::new(),
                });
                sections.len() - 1
            }
        };
        sections[at].slots += 1;
        sections[at].entries.push(entry);
        open = Some(at);
    }
    sections.sort_by(|a, b| {
        (a.title.is_none(), &a.title, &a.key).cmp(&(b.title.is_none(), &b.title, &b.key))
    });
    Some(sections)
}

/// Counts are visually bounded even with a stale suffix. Keep the full
/// integer and freshness on the interactive parent's accessible name.
fn with_count(parent: El, t: &Tokens, key: &str, count: Count, rail: bool) -> El {
    let Some(value) = count.display(true) else {
        return parent;
    };
    let mut badge = el()
        .key(format!("{key}-unread"))
        .min_w(18.)
        .h(18.)
        .px(4.)
        .radius(9.)
        .center()
        .fill(t.accent)
        .child(
            text(value)
                .font(rune::TextStyle::new(11., 600.))
                .color(t.canvas),
        );
    if rail {
        badge = badge.pin(Some(-5.), None, None, Some(-5.));
    }
    parent.child(badge)
}

/// A focusable domain header: a collapse glyph, the title and the slot
/// count; a press collapses or expands the section.
fn domain_header(
    t: &Tokens,
    key: &str,
    title: Option<&str>,
    slots: usize,
    collapsed: bool,
    count: Count,
) -> El {
    let label = title.unwrap_or("Личка");
    let toggle = key.to_owned();
    let header = row()
        .key(format!("domain-{key}"))
        .role("button")
        .label(count.label(&format!("{label}: {slots}")))
        .focusable(true)
        .focus_ring(2.0, -1.0, t.accent)
        .w_full()
        .gap(6.0)
        .pt(6.0)
        .center_y()
        .child(
            text(if collapsed { "›" } else { "⌄" })
                .font(type_::BODY)
                .color(t.muted),
        )
        .child(
            text(format!("{label} ({slots})"))
                .shrink()
                .min_w(0.)
                .wrap_anywhere()
                .max_lines(2)
                .font(type_::MONO_CAPTION.mono())
                .color(t.muted),
        )
        .on_press_tx(move |s: &mut State, tx| {
            let toggle = toggle.clone();
            keys::change_entries(s, tx, move |s| {
                if !s.collapsed_domains.remove(&toggle) {
                    s.collapsed_domains.insert(toggle);
                }
            });
        });
    with_count(header, t, &format!("domain-{key}"), count, false)
}

/// The switcher's domains (TASK-113), deduplicated by key (identity is the
/// key, never the title), ordered like the fleet sections: titled domains by
/// (title, key), the private one («Личка», no title) last. `None` when the
/// switcher is hidden: the Fleet route, an active search, or no slot
/// carrying a domain (a legacy hub).
fn hub_switcher(s: &State) -> Option<Vec<(String, Option<String>)>> {
    if s.route != Route::Session || !fleet::normalized(&s.search.text).is_empty() {
        return None;
    }
    let domains = domains(s);
    (!domains.is_empty()).then_some(domains)
}

fn domains(s: &State) -> Vec<(String, Option<String>)> {
    let mut domains: Vec<(String, Option<String>)> = Vec::new();
    for card in fleet::cards(s) {
        if let Some(domain) = &card.slot.domain
            && !domains.iter().any(|(key, _)| key == &domain.key)
        {
            domains.push((domain.key.clone(), domain.title.clone()));
        }
    }
    domains.sort_by(|a, b| (a.1.is_none(), &a.1, &a.0).cmp(&(b.1.is_none(), &b.1, &b.0)));
    domains
}

/// The mounted chips' keys (TASK-113), for the focus reconcile in
/// `keys::reconcile_entries`; empty while the switcher is hidden.
pub(crate) fn hub_keys(s: &State) -> Vec<String> {
    hub_switcher(s).map_or_else(Vec::new, |domains| {
        std::iter::once("hub-all".to_owned())
            .chain(domains.into_iter().map(|(key, _)| format!("hub-{key}")))
            .collect()
    })
}

/// A switcher press changes only the sidebar's hub (TASK-113) — no
/// conversation selection or navigation, matching the status-filter
/// behavior. Shared by the rail squares and the narrow chips.
fn select_hub(s: &mut State, tx: &mut rune::Tx, key: &str) {
    let domain = if key == "hub-all" {
        None
    } else {
        Some(key.strip_prefix("hub-").unwrap_or(key).to_owned())
    };
    keys::change_entries(s, tx, move |s| s.sidebar_domain = domain);
}

/// One switcher chip: a tab (the toolkit's exposed selected state) with the
/// status chips' accent border as the active marker.
fn hub_chip(t: &Tokens, key: &str, text: &str, label: &str, active: bool) -> El {
    let select = key.to_owned();
    let pressed = select.clone();
    button(key, text, t)
        .role("tab")
        .label(label)
        .focus_selected(active)
        .border(1.0, if active { t.accent } else { t.line })
        .on_key(move |s: &mut State, ev, tx| {
            if !keys::activate(ev, tx) {
                return false;
            }
            select_hub(s, tx, &select);
            true
        })
        .on_press_tx(move |s: &mut State, tx| select_hub(s, tx, &pressed))
}

/// A rail square's label (TASK-116): the domain title without a trailing
/// «-Hub»/« Hub» (case-insensitive), uppercased, at most 3 chars («ВСЕ» is
/// hardcoded for the all-hubs square; «Личка» becomes «ЛИЧ»).
fn abbreviation(title: &str) -> String {
    let mut chars: Vec<char> = title.trim().chars().collect();
    if chars.len() > 4 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        if tail.eq_ignore_ascii_case("-hub") || tail.eq_ignore_ascii_case(" hub") {
            chars.truncate(chars.len() - 4);
        }
    }
    chars
        .into_iter()
        .flat_map(char::to_uppercase)
        .take(3)
        .collect()
}

#[cfg(test)]
#[test]
fn rail_hub_abbreviations() {
    for (title, expected) in [("aB-hUb", "AB"), ("Я hUB", "Я"), ("aßc-Hub", "ASS")] {
        assert_eq!(abbreviation(title), expected, "{title}");
    }
}

/// One rail square (TASK-116, design `desk-fleet` `.space`): the
/// abbreviation centered in a 44×44 box (radius 12), the accent border as
/// the active marker (like the rail's Fleet button), and the domain's
/// waiting-for-user count as a badge pinned top-right, hidden at 0.
fn hub_square(
    t: &Tokens,
    key: &str,
    abbr: &str,
    label: &str,
    badge: usize,
    active: bool,
    unread: Count,
) -> El {
    let select = key.to_owned();
    let pressed = select.clone();
    let mut square = el()
        .key(key)
        .role("tab")
        .label(unread.label(label))
        .focusable(true)
        .focus_selected(active)
        .focus_ring(2.0, 1.0, t.accent)
        .size(44.0, 44.0)
        .center()
        .radius(12.0)
        .fill(t.raised)
        .border(1.0, if active { t.accent.alpha(0.5) } else { t.line })
        .child(
            text(abbr)
                .font(rune::TextStyle::new(12.0, 700.0))
                .color(if active { t.text } else { t.muted }),
        )
        .on_key(move |s: &mut State, ev, tx| {
            if !keys::activate(ev, tx) {
                return false;
            }
            select_hub(s, tx, &select);
            true
        })
        .on_press_tx(move |s: &mut State, tx| select_hub(s, tx, &pressed));
    if badge > 0 {
        square = square.child(
            el().key(format!("{key}-badge"))
                .pin(None, Some(-5.0), Some(-5.0), None)
                .min_w(18.0)
                .h(18.0)
                .px(4.0)
                .center()
                .radius(9.0)
                .fill(t.warning)
                .child(
                    text(badge.to_string())
                        .font(rune::TextStyle::new(11.0, 600.0))
                        .color(t.canvas),
                ),
        );
    }
    with_count(square, t, key, unread, true)
}

/// The rail's hub switcher (TASK-116): «ВСЕ» first, then one square per
/// domain in the chips' order, «Личка» last. A badge counts the domain's
/// slots in the same waiting state the status chips count; «ВСЕ» counts
/// every waiting slot. Mounted by the rail, so it renders only on the
/// layouts that have one; the visibility predicate is the chips' own.
pub(super) fn hub_squares(s: &State, t: &Tokens) -> Option<El> {
    let domains = hub_switcher(s)?;
    let cards = fleet::cards(s);
    let waiting = |domain: Option<&str>| {
        cards
            .iter()
            .filter(|card| {
                card.status == Status::Waiting
                    && domain.is_none_or(|key| {
                        card.slot
                            .domain
                            .as_ref()
                            .is_some_and(|slot_domain| slot_domain.key == key)
                    })
            })
            .count()
    };
    let mut squares = col()
        .key("hub-squares")
        .gap(10.0)
        .items_center()
        .child(hub_square(
            t,
            "hub-all",
            "ВСЕ",
            "Все хабы",
            waiting(None),
            s.sidebar_domain.is_none(),
            s.totals.all,
        ));
    for (key, title) in &domains {
        let label = title.as_deref().unwrap_or("Личка");
        squares = squares.child(hub_square(
            t,
            &format!("hub-{key}"),
            &abbreviation(label),
            label,
            waiting(Some(key)),
            s.sidebar_domain.as_deref() == Some(key.as_str()),
            s.totals.domain(key),
        ));
    }
    Some(squares)
}

/// «Все хабы» plus one chip per domain (TASK-113). Counts are the unfiltered
/// slot counts, like the status chips. TASK-116 moved the switcher into the
/// rail on the layouts that have one; the chips row stays for the narrow
/// layout, where the rail does not render.
fn hub_chips(s: &State, t: &Tokens) -> Option<El> {
    if s.layout != Layout::Narrow {
        return None;
    }
    let domains = hub_switcher(s)?;
    let cards = fleet::cards(s);
    let mut chips = row().key("hub-chips").wrap().gap(4.0).child(hub_chip(
        t,
        "hub-all",
        &format!("Все хабы {}", cards.len()),
        "Все хабы",
        s.sidebar_domain.is_none(),
    ));
    for (key, title) in &domains {
        let count = cards
            .iter()
            .filter(|card| {
                card.slot
                    .domain
                    .as_ref()
                    .is_some_and(|domain| &domain.key == key)
            })
            .count();
        let label = title.as_deref().unwrap_or("Личка");
        chips = chips.child(hub_chip(
            t,
            &format!("hub-{key}"),
            &format!("{label} {count}"),
            label,
            s.sidebar_domain.as_deref() == Some(key.as_str()),
        ));
    }
    Some(chips)
}

/// The phone navigator reveals a section, never scopes Fleet or opens a topic.
pub(super) fn mobile_toggle(s: &State, t: &Tokens) -> El {
    let title = if s.hubs_open {
        "Хабы ▴"
    } else {
        "Хабы ▾"
    };
    let toggle = super::shell::action("mobile-hubs", title, t, |s, tx| {
        tx.instant();
        s.hubs_open = !s.hubs_open;
        tx.focus(
            if s.hubs_open {
                "mobile-all"
            } else {
                "mobile-hubs"
            },
            true,
        );
    })
    .label(s.totals.all.label("Хабы"))
    .gap(5.)
    .px(6.);
    with_count(toggle, t, "mobile-hubs", s.totals.all, false)
}

pub(super) fn mobile_domains(s: &State, t: &Tokens) -> El {
    let mut list = col()
        .key("mobile-list")
        .w_full()
        .gap(3.)
        .pr(super::scroll_inset(s))
        .max_h((s.height * 0.22).clamp(48., 200.))
        .scroll(ScrollSpec::default());
    let choices = std::iter::once((None, "Все".to_owned(), s.totals.all)).chain(
        domains(s).into_iter().map(|(key, title)| {
            let count = s.totals.domain(&key);
            (Some(key), title.unwrap_or_else(|| "Личка".into()), count)
        }),
    );
    for (domain, title, count) in choices {
        let key = domain
            .as_ref()
            .map_or_else(|| "mobile-all".to_owned(), |k| format!("mobile-domain-{k}"));
        let target = domain.clone();
        let entry = row()
            .key(&key)
            .role("button")
            .label(count.label(&title))
            .focusable(true)
            .focus_ring(2., -1., t.accent)
            .w_full()
            .min_h(34.)
            .center_y()
            .gap(6.)
            .px(8.)
            .radius(6.)
            .fill(t.raised)
            .child(
                text(title)
                    .font(type_::BODY)
                    .color(t.text)
                    .max_lines(1)
                    .wrap_anywhere()
                    .grow(1.)
                    .shrink()
                    .min_w(0.),
            )
            .on_press_tx(move |s: &mut State, tx| navigate(s, tx, target.as_deref()))
            .on_key(move |s: &mut State, ev, tx| {
                if !keys::activate(ev, tx) {
                    return false;
                }
                navigate(s, tx, domain.as_deref());
                true
            });
        list = list.child(with_count(entry, t, &key, count, false));
    }
    list.scroll_bar(&s.kit)
}

fn navigate(s: &mut State, tx: &mut rune::Tx, domain: Option<&str>) {
    s.hubs_open = false;
    s.set_route(Route::Fleet, crate::state::Region::Tree, tx);
    s.filter = Filter::All;
    s.search.clear();
    if let Some(key) = domain {
        s.collapsed_domains.remove(key);
        let header = format!("domain-{key}");
        tx.focus(&header, true);
        tx.scroll_into_view_in("tree-scroll", header);
    } else {
        tx.focus("mobile-hubs", true);
        tx.scroll_to_instant("tree-scroll", 0., 0.);
    }
}

/// Renders `entries` into `list` with the existing status sections
/// (1-column) or tile grid (multi-column) and returns the new list and the
/// number of entries rendered.
fn render_entries<'a>(
    s: &State,
    t: &Tokens,
    columns: usize,
    is_fleet: bool,
    entries: impl Iterator<Item = Entry<'a>>,
    cards: &[fleet::Card<'_>],
    mut list: El,
) -> (El, usize) {
    let mut count = 0;
    let mut groups = Vec::new();
    let mut group: Option<El> = None;
    let mut last_section = None;
    for entry in entries {
        count += 1;
        let key = entry.key(s.route);
        match entry {
            Entry::Slot(slot, status) => {
                if let Some(group) = group.take() {
                    groups.push((false, group));
                }
                let card = cards
                    .iter()
                    .find(|c| c.slot.slot == slot.slot)
                    .expect("visible card");
                if is_fleet && columns == 1 {
                    let rank_label = match status {
                        Status::Ended | Status::Offline => "Завершены / нет канала",
                        _ => status.label(),
                    };
                    if last_section != Some(rank_label) {
                        let title = match status {
                            Status::Waiting => "Ждут ответа",
                            Status::Working => "Работают",
                            _ => rank_label,
                        };
                        groups.push((
                            true,
                            text(title)
                                .font(type_::MONO_CAPTION.mono())
                                .color(t.muted)
                                .pt(6.0),
                        ));
                        last_section = Some(rank_label);
                    }
                }
                let state_color = t.status(status);
                let id = slot.slot;
                let active = s.selected == Some(id)
                    && s.open.as_ref().is_none_or(|k| {
                        k.agent.is_none() && slot.session.as_ref() == Some(&k.session)
                    });
                let session = slot
                    .session
                    .as_ref()
                    .and_then(|id| s.client.fleet().sessions.get(id));
                let title = session
                    .and_then(|session| session.title.as_deref())
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(card.folder);
                let location = if slot.ordinal > 1 {
                    format!("{} · {} #{}", card.host, card.folder, slot.ordinal)
                } else {
                    format!("{} · {}", card.host, card.folder)
                };
                let mut metadata = vec![status.label().to_owned()];
                if let Some(session) = session {
                    if let Some(metrics) = &session.metrics {
                        metadata.extend(metrics.model.iter().cloned());
                        metadata.extend(metrics.effort.iter().cloned());
                        if let Some(context) = metrics.context {
                            metadata.push(format!("Контекст {context}%"));
                        }
                    }
                    if let Some(tool) = session.running.first() {
                        metadata.push(tool.line.clone());
                    }
                }
                let unread = s.totals.slots.get(&id).copied().unwrap_or_default();
                let item = row()
                    .key(&key)
                    .role("treeitem")
                    .label(unread.label(&slot.title))
                    .focusable(true)
                    .focus_selected(active)
                    .focus_ring(2.0, -1.0, t.accent)
                    .w_full()
                    .min_h(match (is_fleet, columns) {
                        (true, 1) => 66.0,
                        (true, _) => 92.0,
                        _ => 60.0,
                    })
                    .px(if is_fleet { 12.0 } else { 8.0 })
                    .py(8.0)
                    .gap(8.0)
                    .items_start()
                    .radius(8.0)
                    .fill(if active {
                        t.accent.alpha(0.12)
                    } else {
                        t.panel.alpha(0.0)
                    })
                    .child(el().size(6.0, 6.0).mt(6.0).radius(3.0).fill(state_color))
                    .child(
                        col()
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .gap(3.0)
                            .child(
                                text(title)
                                    .font(type_::TITLE)
                                    .wrap_anywhere()
                                    .max_lines(2)
                                    .color(t.text),
                            )
                            .child(
                                text(location)
                                    .font(type_::LABEL)
                                    .max_lines(1)
                                    .color(t.muted),
                            )
                            .child(
                                text(metadata.join(" · "))
                                    .font(type_::LABEL)
                                    .wrap_anywhere()
                                    .max_lines(2)
                                    .color(state_color),
                            ),
                    )
                    .on_press_tx(move |s: &mut State, tx| keys::open_slot(s, id, tx));
                let mut line = row().w_full().center_y().child(
                    with_count(item, t, &key, unread, false)
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
                if !slot.children.is_empty() {
                    line = line.child(
                        button(
                            &format!("expand-{id}"),
                            if s.expanded.contains(&id) {
                                "⌄"
                            } else {
                                "›"
                            },
                            t,
                        )
                        .tab_index(-1)
                        .on_press_tx(move |s: &mut State, tx| {
                            keys::change_entries(s, tx, |s| {
                                if !s.expanded.remove(&id) {
                                    s.expanded.insert(id);
                                }
                            });
                        }),
                    );
                }
                let group_el = col().w_full().gap(2.0).min_w(0.0);
                group = Some(
                    if is_fleet && (columns > 1 || status == Status::Waiting || active) {
                        group_el
                            .fill(t.panel)
                            .border(1.0, if active { t.accent.alpha(0.5) } else { t.line })
                            .radius(10.0)
                            .child(line)
                    } else {
                        group_el.child(line)
                    },
                );
            }
            Entry::Finished(slot, count) => {
                let session = slot.session.clone();
                let open = session
                    .as_ref()
                    .is_some_and(|id| s.children_open.contains(id));
                group = group.take().map(|group| {
                    group.child(
                        row()
                            .key(key)
                            .role("button")
                            .label(format!("Завершённые: {count}"))
                            .min_h(30.0)
                            .w_full()
                            .px(18.0)
                            .center_y()
                            .gap(6.0)
                            .focusable(true)
                            .focus_ring(2.0, -1.0, t.accent)
                            .child(
                                text(if open { "⌄" } else { "›" })
                                    .font(type_::LABEL)
                                    .color(t.muted),
                            )
                            .child(
                                text(format!("Завершённые ({count})"))
                                    .font(type_::LABEL)
                                    .color(t.muted),
                            )
                            .on_press_tx(move |s: &mut State, tx| {
                                keys::toggle_finished(s, tx, session.clone());
                            }),
                    )
                });
            }
            Entry::Child(slot, child) => {
                let id = slot.slot;
                let feed = child_key(slot, child);
                let active = s.selected == Some(id) && feed.is_some() && s.open == feed;
                let capture = key.clone();
                group = group.take().map(|group| {
                    group.child(
                        row()
                            .key(key)
                            .role("treeitem")
                            .min_h(30.0)
                            .w_full()
                            .px(18.0)
                            .center_y()
                            .focusable(true)
                            .focus_selected(active)
                            .focus_ring(2.0, -1.0, t.accent)
                            .fill(if active {
                                t.accent.alpha(0.12)
                            } else {
                                t.panel.alpha(0.0)
                            })
                            .child(
                                text(child_label(child))
                                    .font(type_::LABEL)
                                    .wrap_anywhere()
                                    .color(if child.running { t.accent } else { t.muted }),
                            )
                            .on_press_tx(move |s: &mut State, tx| {
                                s.tree_cursor = Some(capture.clone());
                                s.open_feed(id, feed.clone(), tx);
                                keys::focus(s, crate::state::Region::Feed, tx);
                            }),
                    )
                });
            }
        }
    }
    if let Some(group) = group {
        groups.push((false, group));
    }
    let mut tiles = Vec::new();
    for (heading, item) in groups {
        if heading || columns == 1 {
            list = list.child(item);
        } else {
            tiles.push(item);
        }
    }
    if !tiles.is_empty() {
        list = list.child(super::dashboard::grid(tiles, columns));
    }
    (list, count)
}

pub(super) fn tree(s: &State, t: &Tokens, columns: usize, priority: Option<El>) -> El {
    let is_fleet = s.route == Route::Fleet;
    let mut list = col()
        .key(keys::TREE)
        .role("tree")
        .w_full()
        .gap(if is_fleet { 10.0 } else { 4.0 })
        .focus_group()
        .on_key(keys::tree);
    let cards = fleet::cards(s);
    let sections = domain_sections(s);
    let grouped = sections.is_some();
    let mut count = 0;
    match sections {
        None => {
            let (rendered, seen) =
                render_entries(s, t, columns, is_fleet, entries(s), &cards, list);
            list = rendered;
            count = seen;
        }
        Some(sections) => {
            for section in sections {
                let collapsed = s.collapsed_domains.contains(&section.key);
                list = list.child(domain_header(
                    t,
                    &section.key,
                    section.title.as_deref(),
                    section.slots,
                    collapsed,
                    s.totals.domain(&section.key),
                ));
                if collapsed {
                    continue;
                }
                let (rendered, seen) = render_entries(
                    s,
                    t,
                    columns,
                    is_fleet,
                    section.entries.into_iter(),
                    &cards,
                    list,
                );
                list = rendered;
                count += seen;
            }
        }
    }
    if count == 0 && !grouped {
        list = list.child(
            text(if s.tree.is_empty() {
                "Нет видимых сессий"
            } else {
                "Нет совпадений"
            })
            .font(type_::BODY)
            .color(t.muted),
        );
    }
    let scroll = col()
        .key("tree-scroll")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .pr(super::scroll_inset(s))
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(if let Some(priority) = priority {
            col()
                .w_full()
                .gap(18.0)
                .child(priority)
                .child(text("Сессии").font(type_::BODY).color(t.muted))
                .child(list)
        } else if let Some(chips) = hub_chips(s, t) {
            col().w_full().gap(4.0).child(chips).child(list)
        } else {
            list
        })
        .scroll_bar(&s.kit);
    let search = text_input(&s.search, type_::BODY)
        .single_line()
        .key(keys::SEARCH)
        .label("Поиск сессий")
        .placeholder("Поиск сессий", t.muted)
        .radius(8.0)
        .w_full()
        .padding(8.0)
        .fill(t.raised)
        .color(t.text)
        .focus_ring(2.0, 1.0, t.accent)
        .on_edit(|s: &mut State| &mut s.search)
        .on_focus_change(|s: &mut State, focused, _| {
            if focused {
                s.g_pending = false;
            }
        })
        .on_input_change(|s: &mut State, tx| keys::reconcile_entries(s, tx, None));
    let mut filters = row().wrap().gap(4.0);
    let scope = sidebar_scope(s);
    for (filter, id, label) in [
        (Filter::Waiting, "filter-waiting", "Ждут"),
        (Filter::Working, "filter-working", "Работают"),
        (Filter::All, "filter-all", "Все"),
    ] {
        // Counts follow the effective hub on the Session route (TASK-113).
        let count = cards
            .iter()
            .filter(|c| {
                filter.includes(c.status)
                    && scope.is_none_or(|key| {
                        c.slot
                            .domain
                            .as_ref()
                            .is_some_and(|domain| domain.key.as_str() == key)
                    })
            })
            .count();
        filters = filters.child(
            button(id, format!("{label} {count}"), t)
                .border(1.0, if s.filter == filter { t.accent } else { t.line })
                .on_key(move |s: &mut State, ev, tx| {
                    if !keys::activate(ev, tx) {
                        return false;
                    }
                    keys::change_entries(s, tx, |s| s.filter = filter);
                    true
                })
                .on_press_tx(move |s: &mut State, tx| {
                    keys::change_entries(s, tx, |s| s.filter = filter)
                }),
        );
    }
    let mut section = col()
        .key("sessions")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .fill(if is_fleet { t.bg.alpha(0.0) } else { t.panel })
        .padding(if columns > 1 { 20.0 } else { 14.0 })
        .gap(10.0);
    if !is_fleet {
        // TASK-116: with a hub selected the heading carries its full title
        // (the rail square shows only the abbreviation); «ВСЕ» — and an
        // active search, which widens the scope — keep «Сессии».
        let heading = sidebar_scope(s)
            .and_then(|key| {
                hub_switcher(s)
                    .and_then(|domains| domains.into_iter().find(|(domain, _)| domain == key))
            })
            .map(|(_, title)| title.unwrap_or_else(|| "Личка".to_owned()))
            .unwrap_or_else(|| "Сессии".to_owned());
        section = section.child(
            text(heading)
                .font(rune::TextStyle::new(16.0, 600.0))
                .color(t.accent),
        );
    } else {
        section = section.pt(if columns > 1 { 4.0 } else { 0.0 });
    }
    if columns > 1 {
        section = section.child(
            row()
                .w_full()
                .gap(10.0)
                .center_y()
                .child(search.max_w(320.0).shrink())
                .child(filters),
        );
    } else {
        section = section.child(search).child(filters.w_full());
    }
    section.child(scroll)
}
