//! The frames of the frontend link (TASK-101).

use cctg_front::fleet::{self, Cursor, Event, Resync, SlotPhase, SlotView, Snapshot};
use cctg_front::proto::{
    self, Bye, ClientInfo, DeviceView, ErrorCode, FrameError, FrontMsg, HubFrontMsg, Role,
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
