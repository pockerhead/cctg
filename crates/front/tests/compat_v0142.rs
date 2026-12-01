//! Wire compatibility with v0.1.42 readers (TASK-112): the new additive
//! fields (`seven_day_window`, `limits_stale`, `domain`) serialize into JSON
//! that the frozen v0.1.42 shapes still parse. Display safety of old
//! clients is the hub's link-level strip (`hub::front`), not serde; this
//! file proves the parse tolerance only.

use serde::Deserialize;
use serde_json::json;

/// v0.1.42 `fleet::MetricsView`, frozen.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "snake_case")]
struct OldMetricsView {
    model: Option<String>,
    effort: Option<String>,
    context: Option<u32>,
    five_hour: Option<u32>,
    seven_day: Option<u32>,
}

/// v0.1.42 `fleet::SlotView`, frozen.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "snake_case")]
struct OldSlotView {
    slot: u32,
    host: String,
    folder: String,
    ordinal: u32,
    current_session: Option<String>,
    state: OldSlotPhase,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OldSlotPhase {
    Alive,
    Dead,
    Waiting,
    NoChannel,
}

#[test]
fn v0142_readers_parse_tagged_metrics() {
    let new = cctg_front::fleet::MetricsView {
        model: Some("Kimi".into()),
        effort: None,
        context: Some(40),
        five_hour: Some(21),
        seven_day: Some(64),
        seven_day_window: Some(cctg_front::fleet::SecondWindow::Month),
        limits_stale: Some(true),
    };
    let old: OldMetricsView = serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
    assert_eq!((old.five_hour, old.seven_day), (Some(21), Some(64)));
    assert_eq!(old.model.as_deref(), Some("Kimi"));
}

#[test]
fn v0142_readers_parse_a_slot_with_a_domain() {
    let new = cctg_front::fleet::SlotView {
        slot: 1,
        host: "box".into(),
        folder: "app".into(),
        ordinal: 2,
        current_session: None,
        state: cctg_front::fleet::SlotPhase::Waiting,
        domain: Some(cctg_front::fleet::Domain {
            key: "g1".into(),
            title: Some("Флот".into()),
        }),
    };
    let old: OldSlotView = serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
    assert_eq!((old.slot, old.ordinal), (1, 2));
    assert!(matches!(old.state, OldSlotPhase::Waiting));
}

#[test]
fn new_readers_parse_v0142_frames() {
    // Old data → new readers: the fields are absent, the defaults hold.
    let old = json!({
        "model": "Opus", "effort": "high", "context": 50,
        "five_hour": 3, "seven_day": 92,
    });
    let new: cctg_front::fleet::MetricsView = serde_json::from_value(old).unwrap();
    assert_eq!(new.seven_day_window, None);
    assert_eq!(new.limits_stale, None);
    let old = json!({
        "slot": 1, "host": "box", "folder": "app", "ordinal": 1,
        "current_session": null, "state": "alive",
    });
    let new: cctg_front::fleet::SlotView = serde_json::from_value(old).unwrap();
    assert_eq!(new.domain, None);
}

#[test]
fn an_unknown_second_window_tag_never_kills_the_reader() {
    let raw = json!({
        "model": null, "effort": null, "context": null,
        "five_hour": 1, "seven_day": 2, "seven_day_window": "quarter",
    });
    let new: cctg_front::fleet::MetricsView = serde_json::from_value(raw).unwrap();
    assert_eq!(
        new.seven_day_window,
        Some(cctg_front::fleet::SecondWindow::Other)
    );
}

/// v0.1.42 `fleet::SessionView`, frozen to the fields the new `compacted`
/// summary must not break.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
#[serde(rename_all = "snake_case")]
struct OldSessionView {
    id: String,
    slot: u32,
    ended: bool,
}

#[test]
fn v0142_readers_parse_a_session_with_a_compaction_summary() {
    let raw = json!({
        "id": "s", "slot": 1, "host": "box", "kind": "top_level",
        "title": null, "ended": false, "channel": true, "waiting": false,
        "turn": false, "interrupt_sent": false, "running": [],
        "compacting": null, "compacted": "Контекст сжат за 59 с: 20% → 0%",
        "metrics": null, "children": [],
    });
    let new: cctg_front::fleet::SessionView = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        new.compacted.as_deref(),
        Some("Контекст сжат за 59 с: 20% → 0%")
    );
    let old: OldSessionView = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!((old.id.as_str(), old.slot, old.ended), ("s", 1, false));
    // And the field absent (an old hub) is None.
    let mut bare = raw;
    bare.as_object_mut().unwrap().remove("compacted");
    let new: cctg_front::fleet::SessionView = serde_json::from_value(bare).unwrap();
    assert_eq!(new.compacted, None);
}

/// v0.1.42 `item::ItemBody::UserMessage`, frozen (the `echo` field of
/// TASK-112 must not break it).
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OldItemBody {
    UserMessage { text: String, origin: String },
}

#[test]
fn v0142_readers_parse_a_user_message_with_an_echo() {
    let new = cctg_front::item::ItemBody::UserMessage {
        text: "привет".into(),
        origin: cctg_front::item::Origin::Channel,
        echo: Some("a1b2c3d4e5f60718".into()),
    };
    let old: OldItemBody = serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
    let OldItemBody::UserMessage { text, origin } = old;
    assert_eq!(text, "привет");
    assert_eq!(origin, "channel");
}
