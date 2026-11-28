//! The frames of the frontend link (TASK-101).

use cctg_front::fleet::{self, Cursor, Event, Resync, SlotPhase, SlotView, Snapshot};
use cctg_front::item::{Item, ItemBody, ItemPage, PageAt};
use cctg_front::proto::{
    self, Bye, ClientInfo, DeviceView, ErrorCode, FrameError, FrontMsg, HubFrontMsg, ReadError,
    Role,
};

fn cursor() -> Cursor {
    Cursor { epoch: 9, seq: 4 }
}

fn slot() -> SlotView {
    SlotView {
        slot: 1,
        host: "box".into(),
        folder: "C:/dev/x".into(),
        ordinal: 1,
        current_session: None,
        state: SlotPhase::Dead,
    }
}

fn device() -> DeviceView {
    DeviceView {
        id: "0a1b2c3d".into(),
        name: "desk".into(),
        role: Role::Frontend,
        joined: 1_700_000_000,
        seen: Some(1_700_000_100),
    }
}

fn up_frames() -> Vec<FrontMsg> {
    vec![
        FrontMsg::AttachFrontend {
            since: None,
            caps: vec![],
            client: ClientInfo::default(),
        },
        FrontMsg::AttachFrontend {
            since: Some(cursor()),
            caps: vec![proto::CAP_FLEET.into()],
            client: ClientInfo {
                name: "rune".into(),
                build: "abc".into(),
            },
        },
        FrontMsg::Ping,
        FrontMsg::Pong,
        FrontMsg::Redeem {
            code: "ABCD-EFGH".into(),
            name: "phone".into(),
        },
    ]
}

fn hub_frames() -> Vec<HubFrontMsg> {
    vec![
        HubFrontMsg::Attached {
            caps: vec![proto::CAP_FLEET.into(), proto::CAP_DEVICES.into()],
            frontend_id: "0a1b2c3d".into(),
            display_name: "Anna".into(),
        },
        HubFrontMsg::Snapshot {
            snapshot: Snapshot {
                cursor: cursor(),
                slots: vec![slot()],
                sessions: vec![],
                interactions: vec![],
            },
            devices: vec![device()],
        },
        HubFrontMsg::Event {
            seq: 5,
            event: Event::SlotUpsert(slot()),
        },
        HubFrontMsg::Event {
            seq: 6,
            event: Event::SlotRemoved { slot: 1 },
        },
        HubFrontMsg::Resync {
            reason: Resync::Lagged,
        },
        HubFrontMsg::Devices {
            devices: vec![device()],
        },
        HubFrontMsg::Ping,
        HubFrontMsg::Pong,
        HubFrontMsg::Error {
            code: ErrorCode::UnknownType,
            about: Some("teleport".into()),
        },
        HubFrontMsg::Error {
            code: ErrorCode::Malformed,
            about: None,
        },
        HubFrontMsg::Redeemed {
            frontend_id: "0a1b2c3d".into(),
            name: "phone".into(),
            secret: "cctgf_0a1b2c3d_secretsecret".into(),
            display_name: "Anna".into(),
        },
        HubFrontMsg::Bye {
            reason: Bye::Revoked,
        },
        HubFrontMsg::Bye { reason: Bye::Busy },
    ]
}

#[test]
fn every_frame_round_trips() {
    for frame in up_frames() {
        let bytes = proto::encode(&frame);
        assert!(!bytes.ends_with(b"\n"));
        assert_eq!(proto::decode_up(&bytes), Ok(frame));
    }
    for frame in hub_frames() {
        assert_eq!(proto::decode_hub(&proto::encode(&frame)), Ok(frame));
    }
}

#[test]
fn a_frame_carries_its_version() {
    let bytes = proto::encode(&FrontMsg::Ping);
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["v"], 1);
    assert_eq!(value["type"], "ping");
}

#[test]
fn another_or_no_version_is_refused() {
    assert_eq!(
        proto::decode_up(br#"{"v":2,"type":"ping"}"#),
        Err(FrameError::Version)
    );
    assert_eq!(
        proto::decode_up(br#"{"type":"ping"}"#),
        Err(FrameError::Version)
    );
    assert_eq!(
        proto::decode_hub(br#"{"v":2,"type":"pong"}"#),
        Err(FrameError::Version)
    );
}

#[test]
fn an_unknown_type_names_only_the_type() {
    assert_eq!(
        proto::decode_up(br#"{"v":1,"type":"teleport","secret":"s3cr3t"}"#),
        Err(FrameError::UnknownType("teleport".into()))
    );
    let long = "ж".repeat(100);
    let frame = format!(r#"{{"v":1,"type":"{long}"}}"#);
    let Err(FrameError::UnknownType(kind)) = proto::decode_up(frame.as_bytes()) else {
        panic!("an unknown type");
    };
    assert!(kind.len() <= 64 && !kind.is_empty());
    assert!(long.starts_with(&kind));
}

#[test]
fn broken_frames_are_malformed() {
    assert_eq!(proto::decode_up(b"{not json"), Err(FrameError::Malformed));
    assert_eq!(proto::decode_up(br#"{"v":1}"#), Err(FrameError::Malformed));
    assert_eq!(
        proto::decode_up(br#"{"v":1,"type":"attach_frontend","since":"x"}"#),
        Err(FrameError::Malformed)
    );
    assert_eq!(
        proto::decode_up(br#"{"v":1,"type":"redeem","code":"x"}"#),
        Err(FrameError::Malformed)
    );
}

#[test]
fn an_attach_without_fields_takes_the_defaults() {
    assert_eq!(
        proto::decode_up(br#"{"v":1,"type":"attach_frontend"}"#),
        Ok(FrontMsg::AttachFrontend {
            since: None,
            caps: vec![],
            client: ClientInfo::default(),
        })
    );
}

#[test]
fn a_client_reads_an_unknown_hub_frame_as_unknown() {
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"weather","sun":true}"#),
        Ok(HubFrontMsg::Unknown)
    );
}

/// Documented: a new event variant fails the whole frame; the client
/// resyncs (capabilities keep it from happening).
#[test]
fn an_unknown_event_variant_is_malformed() {
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"event","seq":3,"event":{"weather":{}}}"#),
        Err(FrameError::Malformed)
    );
}

#[test]
fn unknown_reasons_and_codes_are_other() {
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"bye","reason":"meteor"}"#),
        Ok(HubFrontMsg::Bye { reason: Bye::Other })
    );
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"error","code":"meteor"}"#),
        Ok(HubFrontMsg::Error {
            code: ErrorCode::Other,
            about: None
        })
    );
    assert_eq!(
        proto::decode_hub(
            br#"{"v":1,"type":"devices","devices":[{"id":"a","name":"b","role":"robot","joined":1}]}"#
        ),
        Ok(HubFrontMsg::Devices {
            devices: vec![DeviceView {
                id: "a".into(),
                name: "b".into(),
                role: Role::Other,
                joined: 1,
                seen: None,
            }]
        })
    );
}

#[test]
fn debug_never_shows_a_code_or_a_secret() {
    let redeem = FrontMsg::Redeem {
        code: "ABCD-EFGH".into(),
        name: "phone".into(),
    };
    let shown = format!("{redeem:?}");
    assert!(!shown.contains("ABCD") && shown.contains("phone"));
    let redeemed = HubFrontMsg::Redeemed {
        frontend_id: "0a1b2c3d".into(),
        name: "phone".into(),
        secret: "cctgf_0a1b2c3d_secretsecret".into(),
        display_name: "Anna".into(),
    };
    let shown = format!("{redeemed:?}");
    assert!(!shown.contains("secretsecret") && shown.contains("0a1b2c3d"));
}

#[test]
fn via_names_a_frontend() {
    let via = fleet::Via::Frontend {
        frontend: "0a1b2c3d".into(),
    };
    let json = serde_json::to_string(&via).unwrap();
    assert_eq!(json, r#"{"frontend":{"frontend":"0a1b2c3d"}}"#);
    assert_eq!(serde_json::from_str::<fleet::Via>(&json).unwrap(), via);
}

// TASK-102: the transcript frames.

fn page() -> ItemPage {
    ItemPage {
        from: 10,
        to: 99,
        items: vec![Item {
            offset: 10,
            index: 0,
            at: Some("2026-01-01T00:00:00Z".into()),
            body: ItemBody::AgentText {
                text: "hello".into(),
                answer: Some(true),
            },
        }],
        more: true,
        reset: false,
        missing: false,
    }
}

fn item_up_frames() -> Vec<FrontMsg> {
    let read = |agent: Option<&str>, at| FrontMsg::ReadItems {
        req: 7,
        session: "s-1".into(),
        agent: agent.map(str::to_owned),
        at,
    };
    vec![
        read(None, PageAt::From { from: 0 }),
        read(Some("a0000000000000002"), PageAt::From { from: 42 }),
        read(None, PageAt::Before { to: None }),
        read(Some("a0000000000000002"), PageAt::Before { to: Some(42) }),
        FrontMsg::Watch {
            session: "s-1".into(),
            from: 0,
        },
        FrontMsg::Watch {
            session: "s-1".into(),
            from: 99,
        },
        FrontMsg::Unwatch {
            session: "s-1".into(),
        },
    ]
}

fn item_hub_frames() -> Vec<HubFrontMsg> {
    vec![
        HubFrontMsg::Items {
            req: 7,
            page: page(),
        },
        HubFrontMsg::ItemsFailed {
            req: 7,
            why: ReadError::Busy,
        },
        HubFrontMsg::Live {
            session: "s-1".into(),
            page: page(),
        },
        HubFrontMsg::WatchEnded {
            session: "s-1".into(),
            why: ReadError::NotLive,
        },
    ]
}

#[test]
fn every_transcript_frame_round_trips() {
    for frame in item_up_frames() {
        assert_eq!(proto::decode_up(&proto::encode(&frame)), Ok(frame));
    }
    for frame in item_hub_frames() {
        assert_eq!(proto::decode_hub(&proto::encode(&frame)), Ok(frame));
    }
}

#[test]
fn transcript_frames_have_their_wire_names() {
    let read = proto::encode(&FrontMsg::ReadItems {
        req: 3,
        session: "s".into(),
        agent: None,
        at: PageAt::Before { to: Some(5) },
    });
    let value: serde_json::Value = serde_json::from_slice(&read).unwrap();
    assert_eq!(value["type"], "read_items");
    assert_eq!(value["at"], serde_json::json!({"dir": "before", "to": 5}));
    assert_eq!(proto::CAP_ITEMS, "items");
}

#[test]
fn transcript_frames_take_their_defaults() {
    assert_eq!(
        proto::decode_up(br#"{"v":1,"type":"watch","session":"s"}"#),
        Ok(FrontMsg::Watch {
            session: "s".into(),
            from: 0,
        })
    );
    assert_eq!(
        proto::decode_up(
            br#"{"v":1,"type":"read_items","req":1,"session":"s","at":{"dir":"before"}}"#
        ),
        Ok(FrontMsg::ReadItems {
            req: 1,
            session: "s".into(),
            agent: None,
            at: PageAt::Before { to: None },
        })
    );
}

#[test]
fn every_client_type_is_known() {
    for kind in [
        "attach_frontend",
        "ping",
        "pong",
        "redeem",
        "read_items",
        "watch",
        "unwatch",
    ] {
        let frame = format!(r#"{{"v":1,"type":"{kind}"}}"#);
        assert!(
            !matches!(
                proto::decode_up(frame.as_bytes()),
                Err(FrameError::UnknownType(_))
            ),
            "{kind}"
        );
    }
}

#[test]
fn unknown_directions_and_reasons_are_other() {
    assert_eq!(
        proto::decode_up(
            br#"{"v":1,"type":"read_items","req":1,"session":"s","at":{"dir":"sideways","by":3}}"#
        ),
        Ok(FrontMsg::ReadItems {
            req: 1,
            session: "s".into(),
            agent: None,
            at: PageAt::Other,
        })
    );
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"items_failed","req":2,"why":"meteor"}"#),
        Ok(HubFrontMsg::ItemsFailed {
            req: 2,
            why: ReadError::Other,
        })
    );
    assert_eq!(
        proto::decode_hub(br#"{"v":1,"type":"watch_ended","session":"s","why":"meteor"}"#),
        Ok(HubFrontMsg::WatchEnded {
            session: "s".into(),
            why: ReadError::Other,
        })
    );
}

#[test]
fn debug_of_a_page_shows_no_item_text() {
    let shown = format!(
        "{:?}",
        HubFrontMsg::Items {
            req: 7,
            page: page()
        }
    );
    assert!(
        !shown.contains("hello") && shown.contains("items: 1"),
        "{shown}"
    );
}
