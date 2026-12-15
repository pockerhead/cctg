//! The frames of the frontend link (TASK-101).

use cctg_front::fleet::{self, Cursor, Event, Resync, SlotPhase, SlotView, Snapshot};
use cctg_front::item::{Item, ItemBody, ItemPage, PageAt};
use cctg_front::proto::{
    self, AnswerId, Bye, ClientInfo, DeviceView, ErrorCode, FrameError, FrontMsg, HubFrontMsg,
    ReadError, Role, UnreadState, UnreadTopic,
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
        domain: None,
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
        "viewed",
        "submit",
        "decide",
        "answer",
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

// TASK-107: the action frames.

fn action_up_frames() -> Vec<FrontMsg> {
    vec![
        FrontMsg::Submit {
            op: 1,
            session: "s-1".into(),
            text: "deploy it".into(),
            echo: None,
        },
        FrontMsg::Decide {
            op: 2,
            key: fleet::InteractionKey("p1.0000000000000009".into()),
            behavior: fleet::Behavior::Allow,
        },
        FrontMsg::Answer {
            op: 3,
            key: fleet::InteractionKey("q2.0000000000000009".into()),
            reply: proto::QuestionReply::Answers(vec![fleet::Answer {
                options: vec![0, 2],
                text: Some("and my own words".into()),
            }]),
        },
        FrontMsg::Answer {
            op: 4,
            key: fleet::InteractionKey("q2.0000000000000009".into()),
            reply: proto::QuestionReply::Terminal,
        },
    ]
}

fn action_hub_frames() -> Vec<HubFrontMsg> {
    vec![
        HubFrontMsg::ActionAck {
            op: 1,
            outcome: proto::ActionOutcome::Accepted,
        },
        HubFrontMsg::ActionAck {
            op: 2,
            outcome: proto::ActionOutcome::Typed {
                panel: Some("Bash".into()),
            },
        },
        HubFrontMsg::ActionAck {
            op: 2,
            outcome: proto::ActionOutcome::Typed { panel: None },
        },
        HubFrontMsg::ActionAck {
            op: 3,
            outcome: proto::ActionOutcome::Refused {
                kind: proto::RefusalKind::Decided,
                notice: "Уже решено".into(),
            },
        },
        HubFrontMsg::ActionAck {
            op: 4,
            outcome: proto::ActionOutcome::Unknown,
        },
    ]
}

#[test]
fn every_action_frame_round_trips() {
    for frame in action_up_frames() {
        assert_eq!(proto::decode_up(&proto::encode(&frame)), Ok(frame));
    }
    for frame in action_hub_frames() {
        assert_eq!(proto::decode_hub(&proto::encode(&frame)), Ok(frame));
    }
}

#[test]
fn action_frames_have_their_wire_names() {
    let submit = proto::encode(&FrontMsg::Submit {
        op: 1,
        session: "s".into(),
        text: "x".into(),
        echo: None,
    });
    let value: serde_json::Value = serde_json::from_slice(&submit).unwrap();
    assert_eq!(value["type"], "submit");
    assert_eq!(proto::CAP_ACTIONS, "actions");
    let ack = proto::encode(&HubFrontMsg::ActionAck {
        op: 1,
        outcome: proto::ActionOutcome::Unknown,
    });
    let value: serde_json::Value = serde_json::from_slice(&ack).unwrap();
    assert_eq!(value["type"], "action_ack");
}

/// A build before TASK-107 reads `action_ack` and `unread` as
/// [`HubFrontMsg::Unknown`] and keeps the link.
#[test]
fn an_old_build_reads_an_action_ack_as_unknown() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum OldHubFrontMsg {
        Ping,
        #[serde(other)]
        Unknown,
    }
    let ack = proto::encode(&HubFrontMsg::ActionAck {
        op: 1,
        outcome: proto::ActionOutcome::Accepted,
    });
    let value: serde_json::Value = serde_json::from_slice(&ack).unwrap();
    assert!(matches!(
        serde_json::from_value::<OldHubFrontMsg>(value).unwrap(),
        OldHubFrontMsg::Unknown
    ));
    let unread = proto::encode(&HubFrontMsg::Unread {
        cursor: cursor(),
        revision: 1,
        topics: vec![],
    });
    assert!(matches!(
        serde_json::from_slice::<OldHubFrontMsg>(&unread).unwrap(),
        OldHubFrontMsg::Unknown
    ));
}

#[test]
fn an_unknown_refusal_kind_is_other() {
    assert_eq!(
        proto::decode_hub(
            br#"{"v":1,"type":"action_ack","op":7,"outcome":{"refused":{"kind":"meteor","notice":"n"}}}"#
        ),
        Ok(HubFrontMsg::ActionAck {
            op: 7,
            outcome: proto::ActionOutcome::Refused {
                kind: proto::RefusalKind::Other,
                notice: "n".into(),
            },
        })
    );
}

#[test]
fn debug_of_an_action_shows_no_text() {
    let submit = FrontMsg::Submit {
        op: 1,
        session: "s-1".into(),
        text: "SECRET-PROMPT".into(),
        echo: None,
    };
    let shown = format!("{submit:?}");
    assert!(
        !shown.contains("SECRET-PROMPT") && shown.contains("s-1"),
        "{shown}"
    );
    let ack = HubFrontMsg::ActionAck {
        op: 2,
        outcome: proto::ActionOutcome::Typed {
            panel: Some("SECRET-PANEL".into()),
        },
    };
    let shown = format!("{ack:?}");
    assert!(!shown.contains("SECRET-PANEL"), "{shown}");
    let answer = FrontMsg::Answer {
        op: 3,
        key: fleet::InteractionKey("q2.0000000000000009".into()),
        reply: proto::QuestionReply::Answers(vec![fleet::Answer {
            options: vec![0],
            text: Some("SECRET-ANSWER".into()),
        }]),
    };
    let shown = format!("{answer:?}");
    assert!(
        !shown.contains("SECRET-ANSWER") && shown.contains("q2."),
        "{shown}"
    );
}

/// TASK-112: the worst-case `file_chunk` frame stays under `MAX_UP`, and
/// the helpers round-trip.
#[test]
fn a_worst_case_file_chunk_frame_fits() {
    let bytes = vec![0xAB; proto::FRONT_FILE_CHUNK];
    let frame = proto::file_chunk_frame(u64::MAX, u64::MAX, &bytes);
    let encoded = proto::encode(&frame);
    assert!(
        encoded.len() <= proto::MAX_UP,
        "{} over MAX_UP {}",
        encoded.len(),
        proto::MAX_UP
    );
    let FrontMsg::FileChunk { op, offset, data } = proto::decode_up(&encoded).unwrap() else {
        panic!("a chunk");
    };
    assert_eq!((op, offset), (u64::MAX, u64::MAX));
    assert_eq!(proto::file_chunk_bytes(&data).unwrap(), bytes);
    // Over the chunk limit or not base64: refused.
    let big = proto::file_chunk_frame(1, 0, &vec![0u8; proto::FRONT_FILE_CHUNK + 1]);
    let FrontMsg::FileChunk { data, .. } = big else {
        panic!("a chunk");
    };
    assert_eq!(proto::file_chunk_bytes(&data), None);
    assert_eq!(proto::file_chunk_bytes("!!!"), None);
    assert_eq!(proto::file_chunk_bytes(""), None);
    // The iterator covers every byte in order.
    let all: Vec<u8> = (0..100_000u32).map(|n| (n % 251) as u8).collect();
    let mut assembled = Vec::new();
    let mut at = 0;
    for frame in proto::file_chunk_frames(9, &all) {
        let FrontMsg::FileChunk { offset, data, .. } = frame else {
            panic!("a chunk");
        };
        assert_eq!(offset, at);
        let piece = proto::file_chunk_bytes(&data).unwrap();
        at += piece.len() as u64;
        assembled.extend_from_slice(&piece);
    }
    assert_eq!(assembled, all);
}

// TASK-126: private unread replacements and exact receipts.

#[test]
fn unread_and_viewed_round_trip_only_metadata_at_full_precision() {
    let first = AnswerId {
        offset: 0,
        index: 0,
    };
    let last = AnswerId {
        offset: u64::MAX,
        index: u32::MAX,
    };
    let cursor = Cursor {
        epoch: u64::MAX,
        seq: u64::MAX - 1,
    };
    let topic = UnreadTopic {
        slot: u32::MAX,
        session: "root".into(),
        generation: u64::MAX - 2,
        count: u64::MAX,
        first: Some(first),
        last: Some(last),
        state: UnreadState::Fresh,
    };
    let viewed = FrontMsg::Viewed {
        epoch: cursor.epoch,
        slot: topic.slot,
        session: topic.session.clone(),
        generation: topic.generation,
        ids: vec![first, last],
    };
    let unread = HubFrontMsg::Unread {
        cursor,
        revision: u64::MAX,
        topics: vec![topic],
    };
    let up = proto::encode(&viewed);
    let down = proto::encode(&unread);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&up).unwrap(),
        serde_json::json!({
            "v":1, "type":"viewed", "epoch":u64::MAX, "slot":u32::MAX, "session":"root",
            "generation":u64::MAX - 2, "ids":[{"offset":0,"index":0},{"offset":u64::MAX,"index":u32::MAX}]
        })
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&down).unwrap(),
        serde_json::json!({
            "v":1, "type":"unread", "cursor":cursor, "revision":u64::MAX, "topics":[{
                "slot":u32::MAX, "session":"root", "generation":u64::MAX - 2, "count":u64::MAX,
                "first":first, "last":last, "state":"fresh"
            }]
        })
    );
    assert_eq!(format!("{viewed:?}"), "Viewed { ids: 2 }");
    assert_eq!(format!("{unread:?}"), "Unread { topics: 1 }");
    assert_eq!(proto::decode_up(&up), Ok(viewed));
    assert_eq!(proto::decode_hub(&down), Ok(unread));
}

#[test]
fn unknown_unread_state_is_not_fresh_and_bad_types_are_malformed() {
    let mut value = serde_json::json!({
        "v":1, "type":"unread", "cursor":cursor(), "revision":1, "topics":[{
            "slot":2, "session":"root", "generation":3, "count":0, "state":"catching_up"
        }]
    });
    for (wire, expected) in [
        ("catching_up", UnreadState::CatchingUp),
        ("unavailable", UnreadState::Unavailable),
        ("future", UnreadState::Other),
    ] {
        value["topics"][0]["state"] = wire.into();
        let Ok(HubFrontMsg::Unread { topics, .. }) =
            proto::decode_hub(value.to_string().as_bytes())
        else {
            panic!("expected unread");
        };
        assert_eq!(topics[0].state, expected);
        assert_eq!((topics[0].first, topics[0].last), (None, None));
    }
    value["topics"][0]["count"] = "0".into();
    assert_eq!(
        proto::decode_hub(value.to_string().as_bytes()),
        Err(FrameError::Malformed)
    );
    for ids in [
        "[]",
        "null",
        r#"[{"offset":-1,"index":0}]"#,
        r#"[{"offset":0,"index":4294967296}]"#,
    ] {
        let up = format!(
            r#"{{"v":1,"type":"viewed","epoch":1,"slot":2,"session":"root","generation":3,"ids":{ids}}}"#
        );
        assert_eq!(proto::decode_up(up.as_bytes()), Err(FrameError::Malformed));
    }
}

#[test]
fn unread_requires_both_capabilities_on_each_peer() {
    assert_eq!(proto::CAP_UNREAD, "unread");
    for (caps, expected) in [
        (vec![], false),
        (vec!["items".into()], false),
        (vec!["unread".into()], false),
        (vec!["unread".into(), "items".into()], true),
    ] {
        let attach = FrontMsg::AttachFrontend {
            since: None,
            caps: caps.clone(),
            client: ClientInfo::default(),
        };
        let attached = HubFrontMsg::Attached {
            caps,
            frontend_id: "device".into(),
            display_name: String::new(),
        };
        let Ok(FrontMsg::AttachFrontend { caps, .. }) = proto::decode_up(&proto::encode(&attach))
        else {
            panic!("expected attach");
        };
        assert_eq!(proto::supports_unread(&caps), expected);
        let Ok(HubFrontMsg::Attached { caps, .. }) = proto::decode_hub(&proto::encode(&attached))
        else {
            panic!("expected attached");
        };
        assert_eq!(proto::supports_unread(&caps), expected);
    }
}

#[test]
fn viewed_batches_fit_the_encoded_limit_without_losing_ids() {
    let ids: Vec<_> = (0..4096)
        .map(|index| AnswerId {
            offset: u64::MAX,
            index: u32::MAX - index,
        })
        .collect();
    let session = "ж\"\\\n".repeat(32);
    let batches = proto::viewed_frames(u64::MAX, u32::MAX, &session, u64::MAX, &ids).unwrap();
    assert!(batches.len() > 1);
    let mut all = Vec::new();
    for frame in batches {
        let mut line = proto::encode(&frame);
        line.push(b'\n');
        assert!(line.len() <= proto::MAX_UP);
        assert_eq!(proto::decode_up(&line).as_ref(), Ok(&frame));
        let FrontMsg::Viewed { ids, .. } = frame else {
            panic!("expected viewed");
        };
        assert!(!ids.is_empty());
        all.extend(ids);
    }
    assert_eq!(all, ids);
    assert_eq!(proto::viewed_frames(1, 2, "root", 3, &[]), Some(vec![]));
    assert!(proto::viewed_frames(1, 2, &"x".repeat(proto::MAX_UP), 3, &ids).is_none());
    let oversized = FrontMsg::Viewed {
        epoch: 1,
        slot: 2,
        session,
        generation: 3,
        ids,
    };
    assert_eq!(
        proto::decode_up(&proto::encode(&oversized)),
        Err(FrameError::Malformed)
    );
}

#[test]
fn attachment_frames_round_trip_and_keep_metadata_out_of_debug() {
    use cctg_front::proto::{
        AttachmentEntry, AttachmentFailure, AttachmentKind, TelegramFileState,
    };
    let entry = AttachmentEntry {
        id: "a".repeat(32),
        index: 1,
        group: Some(0),
        name: "report.md".into(),
        size: 25,
        caption: Some("caption".into()),
        kind: AttachmentKind::Document,
        sha256: "b".repeat(64),
        available: true,
        remaining_ms: 60_000,
        telegram: TelegramFileState::Partial,
    };
    let frames = vec![
        HubFrontMsg::Attachments {
            req: 3,
            cursor: cursor(),
            revision: 2,
            session: "session".into(),
            entries: vec![entry],
        },
        HubFrontMsg::AttachmentChunk {
            req: 4,
            session: "session".into(),
            id: "a".repeat(32),
            offset: 32,
            data: "AAAA".into(),
        },
        HubFrontMsg::AttachmentFailed {
            req: 5,
            why: AttachmentFailure::Busy,
        },
    ];
    for frame in &frames {
        let encoded = proto::encode(frame);
        assert_eq!(proto::decode_hub(&encoded).as_ref(), Ok(frame));
    }
    let debug = format!("{:?}", frames[0]);
    assert!(!debug.contains("report.md") && !debug.contains("caption") && !debug.contains("bbbb"));
    let debug = format!("{:?}", frames[1]);
    assert!(!debug.contains("AAAA") && !debug.contains("session"));
    let up = vec![
        FrontMsg::WatchAttachments {
            req: 1,
            session: "session".into(),
        },
        FrontMsg::UnwatchAttachments { req: 1 },
        FrontMsg::ReadAttachment {
            req: 2,
            session: "session".into(),
            id: "a".repeat(32),
            offset: 0,
            watch_req: 1,
        },
    ];
    for frame in &up {
        let encoded = proto::encode(frame);
        assert_eq!(proto::decode_up(&encoded).as_ref(), Ok(frame));
    }
    assert!(!format!("{:?}", up[2]).contains("aaaaaaaa"));
    // Unknown attachment states decode as Other, values stay forward-compatible.
    let unknown = br#"{"v":1,"type":"attachment_failed","req":1,"why":"later"}"#;
    assert_eq!(
        proto::decode_hub(unknown),
        Ok(HubFrontMsg::AttachmentFailed {
            req: 1,
            why: AttachmentFailure::Other
        })
    );
}
