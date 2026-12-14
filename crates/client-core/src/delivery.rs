//! A link-local full replacement. Time is supplied by the caller; countdowns
//! never sample a wall clock or participate in the fleet replay cursor.
use crate::proto::{DeliveryState, TelegramDestination};

#[derive(Default)]
pub(crate) struct Delivery {
    last: Option<(u64, u64)>,
    at: u64,
    pub rows: Vec<TelegramDestination>,
}

impl Delivery {
    pub fn receive(&mut self, epoch: u64, revision: u64, rows: Vec<TelegramDestination>, now: u64) {
        if self.last.is_some_and(|(e, r)| e == epoch && revision <= r) {
            return;
        }
        self.last = Some((epoch, revision));
        self.at = now;
        self.rows = rows;
        self.advance(now);
    }

    pub fn wake(&self) -> Option<u64> {
        self.rows
            .iter()
            .filter(|row| row.state == DeliveryState::Telegram)
            .filter_map(|row| {
                self.at
                    .checked_add(1 + row.remaining_ms.saturating_sub(1) % 1000)
            })
            .min()
    }

    pub fn tick(&mut self, now: u64) -> bool {
        if self.wake().is_none_or(|at| now < at) {
            return false;
        }
        self.advance(now);
        true
    }

    fn advance(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.at);
        self.at = now;
        for row in &mut self.rows {
            if row.state == DeliveryState::Telegram {
                row.remaining_ms = row.remaining_ms.saturating_sub(elapsed);
                if row.remaining_ms == 0 {
                    row.state = DeliveryState::Expired;
                }
            }
        }
    }
}
