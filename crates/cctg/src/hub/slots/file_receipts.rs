//! Per-part receipts of `send_file` transfers (TASK-128).
//!
//! One record per accepted transfer with the parts the agent offered. Every
//! planned copy (the primary and each admitted twin, each a group message)
//! adds one result per part it carries; results arrive by dispatch number
//! before stale handling, so a late twin still counts. Parts aggregate over
//! their copies with independent bits — confirmed, rejected, pending,
//! unknown — and nothing about destinations, routes or Bot API reasons ever
//! leaves this module.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use super::super::api::{AlbumReceipt, ApiError};
use super::super::scheduler::{Delivery, Outcome};
use super::Instant;
use crate::wire::{FileOutcome, FilePartReceipt, FileReceipt, FileStorageState};

/// How long a finalized `(conn, transfer_id)` is remembered so a repeated
/// offer cannot start a second send.
const CLOSED_FOR: Duration = Duration::from_secs(15 * 60);
/// Most finalized ids remembered; oldest go first.
const MAX_CLOSED: usize = super::MAX_QUEUED_MESSAGES;

/// What became of one copy of a part in one Telegram call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyResult {
    Pending,
    Confirmed,
    Rejected,
    Unknown,
}

#[derive(Default)]
struct Part {
    copies: Vec<CopyResult>,
}

struct Record {
    conn: u64,
    transfer_id: u64,
    report: bool,
    parts: Vec<Part>,
    /// All subgroups have been handed off: no new copies will be planned.
    closed: bool,
    /// Dispatched copies whose answer has not arrived.
    active: usize,
    /// Last snapshot sent to an agent that asked for receipts.
    told: Option<Vec<FilePartReceipt>>,
    /// Independent attachment storage state per original part.
    stored: Option<Vec<FileStorageState>>,
    /// A storage write is still on its way.
    storage_pending: bool,
}

struct Correlation {
    record: u64,
    /// Original part index carried by each item of the dispatched op.
    parts: Vec<usize>,
    /// The op is a `SendAlbum` (`Message::album` describes positions).
    album: bool,
    /// Each item's slot in its part's copies list.
    spots: Vec<usize>,
}

struct Closed {
    conn: u64,
    transfer_id: u64,
    until: Instant,
}

/// One answer to send to an agent, or a silent state update for the
/// attachment metadata when a legacy agent must not hear a false verdict.
pub(super) struct Reply {
    pub conn: u64,
    pub transfer_id: u64,
    pub outcome: FileOutcome,
    pub parts: Vec<FileOutcome>,
    pub receipt: Option<FileReceipt>,
    /// Per-part state for the attachment list, independent of the wire text.
    pub state: Vec<FilePartReceipt>,
    /// `false`: observe the state only, send no `file_answer` to the agent.
    pub deliver: bool,
}

#[derive(Default)]
pub(super) struct FileReceipts {
    next_id: u64,
    records: HashMap<u64, Record>,
    /// Transfers still awaiting copies or final answers by `(conn, transfer_id)`.
    open: HashMap<(u64, u64), u64>,
    seqs: HashMap<u64, Correlation>,
    closed: VecDeque<Closed>,
}

impl FileReceipts {
    /// Whether `(conn, transfer_id)` is still active or was finalized lately.
    pub(super) fn known(&mut self, conn: u64, transfer_id: u64, now: Instant) -> bool {
        self.prune(now);
        self.open.contains_key(&(conn, transfer_id))
            || self
                .closed
                .iter()
                .any(|closed| closed.conn == conn && closed.transfer_id == transfer_id)
    }

    /// Starts a record for an accepted, fully assembled transfer. `None`
    /// for an unknown duplicate.
    pub(super) fn start(
        &mut self,
        conn: u64,
        transfer_id: u64,
        report: bool,
        parts: usize,
        stored: Option<Vec<FileStorageState>>,
        now: Instant,
    ) -> Option<u64> {
        if self.known(conn, transfer_id, now) {
            return None;
        }
        self.next_id += 1;
        let id = self.next_id;
        let stored = stored.filter(|states| states.len() == parts);
        let storage_pending = stored
            .as_ref()
            .is_some_and(|states| states.contains(&FileStorageState::Pending));
        self.records.insert(
            id,
            Record {
                conn,
                transfer_id,
                report,
                parts: (0..parts).map(|_| Part::default()).collect(),
                closed: false,
                active: 0,
                told: None,
                stored,
                storage_pending,
            },
        );
        self.open.insert((conn, transfer_id), id);
        Some(id)
    }

    /// The open record of `(conn, transfer_id)`, for a dispatch of its bytes.
    pub(super) fn record_of(&self, conn: u64, transfer_id: u64) -> Option<u64> {
        self.open.get(&(conn, transfer_id)).copied()
    }

    /// Plans a pending copy for `parts` and ties `seq` to its answer.
    pub(super) fn plan(&mut self, record: Option<u64>, seq: u64, parts: &[usize], album: bool) {
        let Some(id) = record else { return };
        let Some(record) = self.records.get_mut(&id) else {
            return;
        };
        let mut spots = Vec::with_capacity(parts.len());
        for &part in parts {
            let Some(bucket) = record.parts.get_mut(part) else {
                return;
            };
            spots.push(bucket.copies.len());
            bucket.copies.push(CopyResult::Pending);
        }
        record.active += 1;
        self.seqs.insert(
            seq,
            Correlation {
                record: id,
                parts: parts.to_vec(),
                album,
                spots,
            },
        );
    }

    /// A copy that never left the hub (reservation or twin dispatch refused).
    pub(super) fn reject(&mut self, record: Option<u64>, parts: &[usize]) {
        let Some(id) = record else { return };
        let Some(record) = self.records.get_mut(&id) else {
            return;
        };
        for &part in parts {
            if let Some(bucket) = record.parts.get_mut(part) {
                bucket.copies.push(CopyResult::Rejected);
            }
        }
    }

    /// All subgroups were handed off: emit the first progress receipt or the
    /// final answer if every copy already finished.
    pub(super) fn close(&mut self, record: Option<u64>, now: Instant) -> Option<Reply> {
        let id = record?;
        let record = self.records.get_mut(&id)?;
        record.closed = true;
        if record.active == 0 && !record.storage_pending {
            return self.finish(id, now);
        }
        if !record.report {
            return None;
        }
        let snapshot = snapshot(record);
        if record.told.as_ref() == Some(&snapshot) {
            return None;
        }
        record.told = Some(snapshot.clone());
        Some(Reply {
            conn: record.conn,
            transfer_id: record.transfer_id,
            outcome: FileOutcome::Other,
            parts: Vec::new(),
            receipt: Some(FileReceipt {
                is_final: false,
                parts: snapshot.clone(),
            }),
            state: snapshot,
            deliver: true,
        })
    }

    /// The answer of dispatch `seq` arrived (once); update its copy.
    pub(super) fn complete(
        &mut self,
        seq: u64,
        delivery: Option<&Delivery>,
        now: Instant,
    ) -> Option<Reply> {
        let correlation = self.seqs.remove(&seq)?;
        let results = classify(delivery, correlation.album, correlation.parts.len());
        let record = self.records.get_mut(&correlation.record)?;
        for ((&part, &spot), result) in correlation
            .parts
            .iter()
            .zip(&correlation.spots)
            .zip(results)
        {
            if let Some(copy) = record
                .parts
                .get_mut(part)
                .and_then(|bucket| bucket.copies.get_mut(spot))
            {
                // A confirmed copy is never discredited by a later answer.
                if *copy != CopyResult::Confirmed {
                    *copy = result;
                }
            }
        }
        record.active = record.active.saturating_sub(1);
        if !record.closed {
            return None;
        }
        if record.active == 0 && !record.storage_pending {
            return self.finish(correlation.record, now);
        }
        if !record.report {
            return None;
        }
        let snapshot = snapshot(record);
        if record.told.as_ref() == Some(&snapshot) {
            return None;
        }
        record.told = Some(snapshot.clone());
        Some(Reply {
            conn: record.conn,
            transfer_id: record.transfer_id,
            outcome: FileOutcome::Other,
            parts: Vec::new(),
            receipt: Some(FileReceipt {
                is_final: false,
                parts: snapshot.clone(),
            }),
            state: snapshot,
            deliver: true,
        })
    }

    /// The storage write ended: update the independent state; finish the
    /// transfer when both Telegram and storage are decided.
    pub(super) fn set_storage(
        &mut self,
        id: u64,
        states: Vec<FileStorageState>,
        now: Instant,
    ) -> Option<Reply> {
        let record = self.records.get_mut(&id)?;
        let len = record.parts.len();
        if states.len() != len {
            return None;
        }
        record.storage_pending = states.contains(&FileStorageState::Pending);
        record.stored = Some(states);
        if !record.closed {
            return None;
        }
        if record.active == 0 && !record.storage_pending {
            return self.finish(id, now);
        }
        if !record.report {
            return None;
        }
        let snapshot = snapshot(record);
        if record.told.as_ref() == Some(&snapshot) {
            return None;
        }
        record.told = Some(snapshot.clone());
        Some(Reply {
            conn: record.conn,
            transfer_id: record.transfer_id,
            outcome: FileOutcome::Other,
            parts: Vec::new(),
            receipt: Some(FileReceipt {
                is_final: false,
                parts: snapshot.clone(),
            }),
            state: snapshot,
            deliver: true,
        })
    }

    /// The final answer of a closed transfer, if the agent is told.
    fn finish(&mut self, id: u64, now: Instant) -> Option<Reply> {
        let record = self.records.remove(&id)?;
        self.open.remove(&(record.conn, record.transfer_id));
        self.remember(record.conn, record.transfer_id, now);
        let state = snapshot(&record);
        let determined = state.iter().all(|part| !part.pending && !part.unknown);
        if !determined {
            // A legacy agent hears nothing and waits out SENT_WAIT; an agent
            // that asked for receipts gets the honest final state. With a
            // stored copy the silent state still updates its Telegram mark.
            if !record.report && record.stored.is_none() {
                return None;
            }
            return Some(Reply {
                conn: record.conn,
                transfer_id: record.transfer_id,
                outcome: FileOutcome::Other,
                parts: Vec::new(),
                receipt: record.report.then(|| FileReceipt {
                    is_final: true,
                    parts: state.clone(),
                }),
                state,
                deliver: record.report,
            });
        }
        let sent: Vec<bool> = state.iter().map(|part| part.confirmed).collect();
        let any = sent.iter().any(|&sent| sent);
        let stored_maybe = record.stored.as_ref().is_some_and(|states| {
            states.iter().any(|state| {
                matches!(
                    state,
                    FileStorageState::Available
                        | FileStorageState::Pending
                        | FileStorageState::Unknown
                )
            })
        });
        let stored_available = record
            .stored
            .as_ref()
            .is_some_and(|states| states.contains(&FileStorageState::Available));
        // Bytes already reached the hub's temporary store: a legacy agent
        // must not hear a false "nothing was sent" and retry.
        let silent = !any && !record.report && stored_maybe;
        let outcome = if any {
            FileOutcome::Sent
        } else if record.report && stored_available {
            FileOutcome::Other
        } else {
            FileOutcome::Failed
        };
        let parts = if record.parts.len() > 1 {
            sent.iter()
                .map(|&sent| {
                    if sent {
                        FileOutcome::Sent
                    } else {
                        FileOutcome::Failed
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        Some(Reply {
            conn: record.conn,
            transfer_id: record.transfer_id,
            outcome,
            parts,
            receipt: record.report.then(|| FileReceipt {
                is_final: true,
                parts: state.clone(),
            }),
            state,
            deliver: !silent,
        })
    }

    fn remember(&mut self, conn: u64, transfer_id: u64, now: Instant) {
        self.closed.push_back(Closed {
            conn,
            transfer_id,
            until: now + CLOSED_FOR,
        });
        self.prune(now);
    }

    /// Forgets expired finalized ids and bounds the cache.
    pub(super) fn prune(&mut self, now: Instant) {
        while self
            .closed
            .front()
            .is_some_and(|closed| closed.until <= now)
        {
            self.closed.pop_front();
        }
        while self.closed.len() > MAX_CLOSED {
            self.closed.pop_front();
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.closed.iter().map(|closed| closed.until).min()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.records.is_empty() && self.seqs.is_empty() && self.open.is_empty()
    }
}

/// Independent bits per original part, in offer order.
fn snapshot(record: &Record) -> Vec<FilePartReceipt> {
    record
        .parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let mut receipt = FilePartReceipt {
                stored: record
                    .stored
                    .as_ref()
                    .and_then(|states| states.get(index).copied()),
                ..Default::default()
            };
            for copy in &part.copies {
                match copy {
                    CopyResult::Confirmed => receipt.confirmed = true,
                    CopyResult::Rejected => receipt.rejected = true,
                    CopyResult::Pending => receipt.pending = true,
                    CopyResult::Unknown => receipt.unknown = true,
                }
            }
            if part.copies.is_empty() {
                receipt.unknown = true;
            }
            receipt
        })
        .collect()
}

/// What one dispatched call proves about each of its items.
fn classify(delivery: Option<&Delivery>, album: bool, items: usize) -> Vec<CopyResult> {
    let all = |result: CopyResult| vec![result; items];
    let Some(delivery) = delivery else {
        return all(CopyResult::Unknown);
    };
    match delivery {
        Ok(Outcome::Sent(message)) => {
            if album {
                match message.album() {
                    Some(AlbumReceipt { expected, ids })
                        if *expected == items && ids.len() == items =>
                    {
                        ids.iter()
                            .map(|&id| {
                                if id > 0 && ids.iter().filter(|&&other| other == id).count() == 1 {
                                    CopyResult::Confirmed
                                } else {
                                    CopyResult::Unknown
                                }
                            })
                            .collect()
                    }
                    // No usable position map: never call the whole group sent.
                    _ => all(CopyResult::Unknown),
                }
            } else if message.message_id > 0 {
                all(CopyResult::Confirmed)
            } else {
                all(CopyResult::Unknown)
            }
        }
        Ok(_) => all(CopyResult::Unknown),
        Err(ApiError::RetryAfter(_)) => all(CopyResult::Pending),
        Err(ApiError::Telegram { code, .. }) => {
            if *code == 429 {
                all(CopyResult::Pending)
            } else if (400..=499).contains(code) {
                all(CopyResult::Rejected)
            } else {
                all(CopyResult::Unknown)
            }
        }
        Err(ApiError::Http(_) | ApiError::Decode(_) | ApiError::Deferred(_)) => {
            all(CopyResult::Unknown)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::api::Message;
    use crate::wire::FileOutcome;
    use std::time::Duration;

    fn sent(message_id: i64) -> Delivery {
        Ok(Outcome::Sent(Message {
            message_id,
            ..Message::default()
        }))
    }

    fn album(ids: Vec<i64>) -> Delivery {
        Ok(Outcome::Sent(Message {
            message_id: ids.first().copied().unwrap_or(0),
            media: Box::new(crate::hub::api::MessageMedia {
                album: Some(AlbumReceipt {
                    expected: ids.len(),
                    ids,
                }),
                ..Default::default()
            }),
            ..Message::default()
        }))
    }

    fn refused(code: i64) -> Delivery {
        Err(ApiError::Telegram {
            code,
            description: "Bad Request: refused".into(),
        })
    }

    #[test]
    fn report_gets_progress_then_a_final_receipt() {
        let mut receipts = FileReceipts::default();
        let now = Instant::now();
        let record = receipts.start(1, 10, true, 1, None, now).unwrap();
        receipts.plan(Some(record), 100, &[0], false);
        let progress = receipts.close(Some(record), now).unwrap();
        assert_eq!(progress.outcome, FileOutcome::Other);
        let receipt = progress.receipt.unwrap();
        assert!(!receipt.is_final);
        assert!(receipt.parts[0].pending);

        let done = receipts
            .complete(100, Some(&sent(5)), now)
            .expect("final receipt");
        assert_eq!(done.outcome, FileOutcome::Sent);
        assert!(
            done.parts.is_empty(),
            "a single file keeps legacy parts empty"
        );
        let receipt = done.receipt.unwrap();
        assert!(receipt.is_final);
        assert!(receipt.parts[0].confirmed);
        assert!(!receipt.parts[0].pending && !receipt.parts[0].unknown);

        // A duplicate completion changes nothing and sends nothing.
        assert!(receipts.complete(100, Some(&sent(5)), now).is_none());
        assert!(receipts.is_empty());
        assert!(receipts.known(1, 10, now));
    }

    #[test]
    fn a_single_send_needs_a_positive_message_id() {
        let now = Instant::now();
        let mut legacy = FileReceipts::default();
        let record = legacy.start(1, 11, false, 1, None, now).unwrap();
        legacy.plan(Some(record), 1, &[0], false);
        assert!(legacy.close(Some(record), now).is_none());
        // Default message id 0 proves nothing: a legacy agent hears silence.
        assert!(legacy.complete(1, Some(&sent(0)), now).is_none());
        assert!(legacy.is_empty());

        let mut reported = FileReceipts::default();
        let record = reported.start(1, 12, true, 1, None, now).unwrap();
        reported.plan(Some(record), 2, &[0], false);
        reported.close(Some(record), now);
        let done = reported.complete(2, Some(&sent(0)), now).unwrap();
        assert_eq!(done.outcome, FileOutcome::Other, "unknown, not failed");
        assert!(done.receipt.unwrap().parts[0].unknown);
    }

    #[test]
    fn album_positions_are_confirmed_independently_and_bad_ids_are_unknown() {
        let now = Instant::now();
        let mut receipts = FileReceipts::default();
        let record = receipts.start(1, 20, true, 2, None, now).unwrap();
        receipts.plan(Some(record), 3, &[0, 1], true);
        receipts.close(Some(record), now);
        let done = receipts
            .complete(3, Some(&album(vec![7, 0])), now)
            .expect("structured final");
        assert_eq!(done.outcome, FileOutcome::Other);
        let receipt = done.receipt.unwrap();
        assert!(receipt.is_final);
        assert!(receipt.parts[0].confirmed && !receipt.parts[0].unknown);
        assert!(receipt.parts[1].unknown && !receipt.parts[1].confirmed);

        let mut duplicate = FileReceipts::default();
        let record = duplicate.start(1, 21, true, 2, None, now).unwrap();
        duplicate.plan(Some(record), 4, &[0, 1], true);
        duplicate.close(Some(record), now);
        let done = duplicate
            .complete(4, Some(&album(vec![9, 9])), now)
            .unwrap();
        assert_eq!(done.outcome, FileOutcome::Other);
        let receipt = done.receipt.unwrap();
        assert!(receipt.is_final);
        assert!(receipt.parts.iter().all(|part| part.unknown));

        let mut missing = FileReceipts::default();
        let record = missing.start(1, 22, true, 2, None, now).unwrap();
        missing.plan(Some(record), 5, &[0, 1], true);
        missing.close(Some(record), now);
        let done = missing.complete(5, Some(&sent(8)), now).unwrap();
        assert_eq!(
            done.outcome,
            FileOutcome::Other,
            "no album receipt map means unknown, never all sent"
        );
        assert!(done.receipt.unwrap().parts.iter().all(|part| part.unknown));
    }

    #[test]
    fn explicit_refusals_fail_while_pending_and_unknown_stay_silent_for_legacy() {
        let now = Instant::now();
        let mut receipts = FileReceipts::default();
        let record = receipts.start(1, 30, false, 2, None, now).unwrap();
        receipts.plan(Some(record), 6, &[0, 1], true);
        receipts.close(Some(record), now);
        let done = receipts
            .complete(6, Some(&refused(400)), now)
            .expect("proven full refusal");
        assert_eq!(done.outcome, FileOutcome::Failed);
        assert_eq!(done.parts, vec![FileOutcome::Failed, FileOutcome::Failed]);
        assert!(done.receipt.is_none());

        for (key, delivery, flag) in [
            (
                31u64,
                Err::<Outcome, ApiError>(ApiError::RetryAfter(Duration::from_secs(3))),
                "pending",
            ),
            (
                32,
                Err::<Outcome, ApiError>(ApiError::Telegram {
                    code: 502,
                    description: "Bad Gateway".into(),
                }),
                "unknown",
            ),
            (
                33,
                Err::<Outcome, ApiError>(ApiError::Deferred(Instant::now())),
                "unknown",
            ),
            (
                34,
                Err::<Outcome, ApiError>(ApiError::Decode(
                    serde_json::from_str::<i64>("x").unwrap_err(),
                )),
                "unknown",
            ),
        ] {
            let mut legacy = FileReceipts::default();
            let record = legacy.start(1, key, false, 1, None, now).unwrap();
            legacy.plan(Some(record), 60 + key, &[0], false);
            legacy.close(Some(record), now);
            assert!(
                legacy.complete(60 + key, Some(&delivery), now).is_none(),
                "{flag} keeps a legacy agent silent"
            );

            let mut reported = FileReceipts::default();
            let record = reported.start(1, key, true, 1, None, now).unwrap();
            reported.plan(Some(record), 60 + key, &[0], false);
            reported.close(Some(record), now);
            let done = reported
                .complete(60 + key, Some(&delivery), now)
                .expect("structured final");
            assert_eq!(done.outcome, FileOutcome::Other);
            let part = done.receipt.unwrap().parts[0];
            if flag == "pending" {
                assert!(part.pending && !part.unknown && !part.rejected);
            } else {
                assert!(part.unknown && !part.pending && !part.rejected);
            }
        }
    }

    #[test]
    fn a_local_refusal_is_rejected_distinct_from_a_lost_answer() {
        let now = Instant::now();
        let mut receipts = FileReceipts::default();
        let record = receipts.start(1, 40, true, 1, None, now).unwrap();
        receipts.reject(Some(record), &[0]);
        let done = receipts.close(Some(record), now).expect("determined");
        assert_eq!(done.outcome, FileOutcome::Failed);
        let part = done.receipt.unwrap().parts[0];
        assert!(part.rejected && !part.pending && !part.unknown);

        let mut lost = FileReceipts::default();
        let record = lost.start(1, 41, true, 1, None, now).unwrap();
        lost.plan(Some(record), 7, &[0], false);
        lost.close(Some(record), now);
        let done = lost.complete(7, None, now).expect("structured final");
        assert_eq!(done.outcome, FileOutcome::Other);
        assert!(done.receipt.unwrap().parts[0].unknown);
    }

    #[test]
    fn finalized_ids_are_remembered_only_for_their_ttl() {
        let mut receipts = FileReceipts::default();
        let now = Instant::now();
        let record = receipts.start(1, 50, false, 1, None, now).unwrap();
        receipts.plan(Some(record), 9, &[0], false);
        receipts.close(Some(record), now);
        receipts.complete(9, Some(&sent(1)), now);
        assert!(receipts.known(1, 50, now));
        // A repeated offer cannot start a second send.
        assert!(receipts.start(1, 50, false, 1, None, now).is_none());
        receipts.prune(now + CLOSED_FOR + Duration::from_secs(1));
        assert!(!receipts.known(1, 50, now + CLOSED_FOR + Duration::from_secs(1)));
    }

    #[test]
    fn a_legacy_stored_rejection_stays_silent_but_observes_its_state() {
        let now = Instant::now();
        let mut receipts = FileReceipts::default();
        let record = receipts
            .start(
                1,
                60,
                false,
                1,
                Some(vec![FileStorageState::Available]),
                now,
            )
            .unwrap();
        receipts.plan(Some(record), 13, &[0], false);
        assert!(receipts.close(Some(record), now).is_none());
        let done = receipts
            .complete(13, Some(&refused(400)), now)
            .expect("silent observation for the attachment metadata");
        assert!(!done.deliver, "a legacy agent gets no file_answer here");
        assert!(done.receipt.is_none());
        assert!(done.state[0].rejected && !done.state[0].confirmed);
    }
}
