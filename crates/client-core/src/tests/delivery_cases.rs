use super::*;
use crate::proto::{CAP_TELEGRAM_DELIVERY, DeliveryState, TelegramDestination};

fn replacement(revision: u64, remaining_ms: u64) -> HubFrontMsg {
    HubFrontMsg::TelegramDelivery {
        epoch: 3,
        revision,
        destinations: vec![TelegramDestination {
            key: "opaque".into(),
            label: "Forum".into(),
            state: DeliveryState::Telegram,
            remaining_ms,
            backlog: 2,
        }],
    }
}

fn attach(core: &mut Core) {
    frame(
        core,
        HubFrontMsg::Attached {
            caps: vec![CAP_TELEGRAM_DELIVERY.into()],
            frontend_id: "desk".into(),
            display_name: "Test".into(),
        },
    );
    snapshot(core, vec![]);
}

#[test]
fn delivery_is_link_scoped_and_expiry_is_not_success() {
    let (mut core, wire) = client(MemStore::with_saved(saved(ws())));
    core.on_link(LinkEvent::Up, 0);
    assert!(
        matches!(frames(&wire).as_slice(), [FrontMsg::AttachFrontend { caps, .. }] if caps.iter().any(|c| c == CAP_TELEGRAM_DELIVERY))
    );
    attach(&mut core);
    frame_at(&mut core, replacement(2, 1_030), 5);
    assert_eq!(core.next_wake(), Some(35));
    core.on_tick(35, 0);
    assert_eq!(core.telegram_delivery()[0].remaining_ms, 1_000);
    frame_at(&mut core, replacement(1, 50_000), 40);
    frame_at(&mut core, replacement(2, 50_000), 41);
    assert_eq!(core.telegram_delivery()[0].remaining_ms, 1_000);
    frame_at(&mut core, replacement(3, 5), 42);
    assert_eq!(core.next_wake(), Some(47));
    core.on_tick(47, 0);
    assert_eq!(core.telegram_delivery()[0].state, DeliveryState::Expired);
    assert_eq!(core.next_wake(), Some(142));
    frame_at(
        &mut core,
        HubFrontMsg::Resync {
            reason: Resync::Restarted,
        },
        48,
    );
    assert!(core.telegram_delivery().is_empty());
    frame_at(&mut core, replacement(4, 99), 49);
    assert!(core.telegram_delivery().is_empty());
    snapshot(&mut core, vec![]);
    frame(&mut core, replacement(2, 99));
    assert!(core.telegram_delivery().is_empty());
    frame(&mut core, replacement(4, 90));
    assert_eq!(core.telegram_delivery().len(), 1);
    core.command(Command::Reconnect, 0, 0);
    assert!(core.telegram_delivery().is_empty());
    core.on_link(LinkEvent::Up, 0);
    attached(&mut core);
    frame(&mut core, replacement(5, 90));
    assert!(core.telegram_delivery().is_empty());
    assert!(matches!(core.phase(), Phase::Attached { .. }));
    core.command(Command::Reconnect, 0, 0);
    core.on_link(LinkEvent::Up, 0);
    attach(&mut core);
    frame(&mut core, replacement(1, 90));
    assert_eq!(core.telegram_delivery().len(), 1);
    frame(
        &mut core,
        HubFrontMsg::TelegramDelivery {
            epoch: 3,
            revision: 2,
            destinations: vec![],
        },
    );
    assert!(core.telegram_delivery().is_empty());
    frame(&mut core, replacement(3, 90));
    core.command(Command::Forget, 0, 0);
    assert!(core.telegram_delivery().is_empty());
}
