use crate::{
    driver, keys,
    view::{Layout, fleet, tree},
    view_prefs::{Position, Restore, View, ViewPrefs},
};
use cctg_client_core::{
    AttachmentOutcome, Client, ClientConfig, Command, Detail, FeedKey, Host, LinkError, LinkEvent,
    OpKind, OpView, Phase, Row, RowId, SlotNode, Store, Transport, parse_link,
    proto::{CAP_ACTIONS, QuestionReply},
    protocol_fleet::{Answer, Behavior, InteractionKey, InteractionState, Question},
};
use rune::{Live, ScrollPos, Tx, edit::TextEdit, prefs::Prefs, time};
use rune_kit::{
    ComboboxState, Kit,
    diff::{DiffMode, DiffState, FileDiff},
};
use std::sync::Arc;
use std::time::Duration;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ops::Range,
    rc::Rc,
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Ring {
    pub seq: u32,
    pub at: [f32; 2],
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Region {
    #[default]
    Tree,
    Feed,
    Dock,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Route {
    #[default]
    Fleet,
    Session,
}

/// The local draft of one `AskUserQuestion` card (TASK-107); the
/// authoritative state stays the fleet event.
#[derive(Default)]
pub(crate) struct QuestionDraft {
    pub answers: Vec<DraftAnswer>,
}

pub(crate) struct DraftAnswer {
    pub picked: Vec<usize>,
    pub other: TextEdit,
}

impl Default for DraftAnswer {
    fn default() -> Self {
        Self {
            picked: Vec::new(),
            other: TextEdit::new(""),
        }
    }
}

impl QuestionDraft {
    fn new(questions: usize) -> Self {
        Self {
            answers: (0..questions).map(|_| DraftAnswer::default()).collect(),
        }
    }

    /// Every question answered by the hub's rules (`answer_all`).
    pub(crate) fn valid(&self, questions: &[Question]) -> bool {
        self.answers.len() == questions.len()
            && self
                .answers
                .iter()
                .zip(questions)
                .all(|(answer, question)| answer.valid(question))
    }

    pub(crate) fn answers(&self) -> Vec<Answer> {
        self.answers.iter().map(DraftAnswer::to_answer).collect()
    }
}

impl DraftAnswer {
    fn text(&self) -> Option<String> {
        let text = self.other.text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Single-select: exactly one option or own text; multi-select: any
    /// options and/or own text, at least one of the two.
    pub(crate) fn valid(&self, question: &Question) -> bool {
        let text = self.text().is_some();
        if question.multi_select {
            !self.picked.is_empty() || text
        } else {
            (self.picked.len() == 1 && !text) || (self.picked.is_empty() && text)
        }
    }

    pub(crate) fn to_answer(&self) -> Answer {
        Answer {
            options: self.picked.clone(),
            text: self.text(),
        }
    }
}

/// A pasted image waiting for its send (TASK-113): the target root is
/// pinned at paste time; a submit against any other root drops the stage
/// instead of silently retargeting the upload.
pub struct Staged {
    pub root: String,
    pub name: String,
    pub png: Vec<u8>,
}

mod reading;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct PendingAttachmentSave {
    pub session: String,
    pub id: String,
    pub bytes: Vec<u8>,
}

pub struct State {
    window_focused: bool,
    visit: reading::Visit,
    pub(crate) totals: fleet::Totals,
    pub(crate) hubs_open: bool,
    pub(crate) delivery_open: bool,
    pub client: Client<Box<dyn Transport>, Box<dyn Store>>,
    pub detail: Detail,
    pub selected: Option<u32>,
    pub open: Option<FeedKey>,
    pub route: Route,
    pub(crate) layout: Layout,
    pub(crate) height: f32,
    pub(crate) details_open: bool,
    pub(crate) filter: fleet::Filter,
    pub(crate) search: TextEdit,
    /// The sidebar's selected hub (TASK-113): a `Domain.key`, `None` =
    /// «Все хабы». Session route only; the Fleet dashboard ignores it.
    pub sidebar_domain: Option<String>,
    pub(crate) tree: Vec<Host>,
    pub(crate) expanded: HashSet<u32>,
    /// Collapsed fleet-domain sections on the dashboard (TASK-112), by
    /// domain key.
    pub collapsed_domains: HashSet<String>,
    /// The last local attach failure (TASK-112), shown in the composer.
    pub attach_notice: Option<String>,
    /// The last attachment save result, shown with the cards (TASK-128).
    pub(crate) attachment_notice: Option<String>,
    /// Bytes waiting for the native save dialog's answer (TASK-128).
    #[cfg(not(target_arch = "wasm32"))]
    pending_attachment_save: Option<PendingAttachmentSave>,
    /// The composer's staged image (TASK-113), sent as a file on the next
    /// submit; one at a time, a new paste replaces it.
    pub staged: Option<Staged>,
    /// Posts the file read's result back from its worker thread
    /// (TASK-112); `None` in headless tests, where the read is inline.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) app_handle: Option<rune::AppHandle<State>>,
    /// Root sessions whose finished children are unfolded in the tree
    /// (TASK-112), by session id (never the reusable slot number).
    pub children_open: HashSet<String>,
    pub(crate) tree_cursor: Option<String>,
    pub(crate) region: Region,
    pub(crate) cursor: Option<String>,
    pub(crate) rows: Arc<[Row]>,
    pub(crate) row_keys: Vec<String>,
    pub(crate) child: Option<(String, FeedKey)>,
    pub(crate) diff: Option<(String, DiffState)>,
    pub(crate) diff_mode: DiffMode,
    pub(crate) kit: Kit,
    pub(crate) palette: ComboboxState,
    pub(crate) palette_return: Option<String>,
    pub(crate) g_pending: bool,
    pub(crate) editing_join: bool,
    pub(crate) confirm_forget: bool,
    pub(crate) join_draft: TextEdit,
    pub(crate) name_draft: TextEdit,
    pub(crate) ws_draft: TextEdit,
    pub(crate) composer: TextEdit,
    // Local edits by (ended root, refused echo). Never sent.
    pub(crate) recovery: HashMap<(String, String), TextEdit>,
    pub(crate) questions: HashMap<String, QuestionDraft>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) ws_edited: bool,
    pub(crate) form_error: Option<&'static str>,
    pub(crate) scroll: ScrollMemory,
    pub(crate) pointer: Live<[f32; 2]>,
    pub(crate) ring: Ring,
    pub(crate) backend: String,
    pub(crate) system_material: bool,
    prefs: ViewPrefs,
    cold_restore: Option<Restore>,
    selected_root: Option<String>,
    position: Option<Position>,
    generation: Option<u64>,
    pub(crate) row_ids: Arc<[RowId]>,
    rng: u64,
    started: time::Instant,
}

#[derive(Default)]
pub(crate) struct ScrollMemory {
    reading: reading::Reading,
    pub pos: Rc<Cell<Option<ScrollPos>>>,
    pub mount: u64,
    pub viewport: Option<[f32; 4]>,
    pub visible: Range<usize>,
    pub rects: HashMap<String, [f32; 4]>,
    pending: Option<PendingRestore>,
    seen: Option<(Position, f64)>,
}

#[derive(Clone, Copy)]
struct PendingRestore {
    position: Position,
    attempts: u8,
    measurement: Option<[f32; 4]>,
}

impl PendingRestore {
    fn new(position: Position) -> Self {
        Self {
            position,
            attempts: 0,
            measurement: None,
        }
    }
}

impl ScrollMemory {
    fn nearby(&self) -> Range<usize> {
        self.visible.start.saturating_sub(32)..self.visible.end.saturating_add(32)
    }
}

impl State {
    pub fn new(transport: Box<dyn Transport>, store: Box<dyn Store>, prefs: Prefs) -> Self {
        let prefs = ViewPrefs::new(prefs);
        let detail = prefs.detail();
        let cold_restore = prefs.restore();
        let mut rng = time::system_now()
            .duration_since(time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
            .max(1);
        // One draw seeds the client's op ids (TASK-107) on native and wasm.
        let op_seed = xorshift(&mut rng);
        Self {
            window_focused: false,
            visit: Default::default(),
            totals: Default::default(),
            hubs_open: false,
            delivery_open: false,
            client: Client::new(
                transport,
                store,
                ClientConfig::default(),
                if cfg!(target_arch = "wasm32") {
                    "cctg-web"
                } else {
                    "cctg-desktop"
                },
                option_env!("CCTG_BUILD_ID")
                    .unwrap_or(env!("CARGO_PKG_VERSION"))
                    .into(),
                op_seed,
                0,
            ),
            detail,
            selected: None,
            open: None,
            route: Route::Fleet,
            layout: Layout::default(),
            height: 800.0,
            details_open: false,
            filter: fleet::Filter::All,
            search: TextEdit::new(""),
            sidebar_domain: None,
            tree: Vec::new(),
            expanded: HashSet::new(),
            collapsed_domains: HashSet::new(),
            attach_notice: None,
            attachment_notice: None,
            #[cfg(not(target_arch = "wasm32"))]
            pending_attachment_save: None,
            staged: None,
            #[cfg(not(target_arch = "wasm32"))]
            app_handle: None,
            children_open: HashSet::new(),
            tree_cursor: None,
            region: Region::Tree,
            cursor: None,
            rows: Arc::from([]),
            row_keys: Vec::new(),
            child: None,
            diff: None,
            diff_mode: DiffMode::Unified,
            kit: Kit::neutral(true),
            palette: ComboboxState::default(),
            palette_return: None,
            g_pending: false,
            editing_join: false,
            confirm_forget: false,
            join_draft: {
                let mut edit = TextEdit::new("");
                edit.set_secure(true);
                edit
            },
            name_draft: TextEdit::new(driver::default_name()),
            ws_draft: TextEdit::new(driver::page_ws().unwrap_or_default()),
            composer: TextEdit::new(""),
            recovery: HashMap::new(),
            questions: HashMap::new(),
            #[cfg(target_arch = "wasm32")]
            ws_edited: false,
            form_error: None,
            scroll: ScrollMemory::default(),
            pointer: Live::new([-10_000.0, -10_000.0]),
            ring: Ring::default(),
            backend: String::new(),
            system_material: false,
            prefs,
            cold_restore,
            selected_root: None,
            position: None,
            generation: None,
            row_ids: Arc::from([]),
            rng,
            started: time::now(),
        }
    }

    pub(crate) fn join_screen(&self) -> bool {
        self.editing_join
            || matches!(
                self.client.phase(),
                Phase::NoCredentials { .. } | Phase::NeedsLink { .. } | Phase::Redeeming
            )
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn jitter(&mut self) -> u32 {
        xorshift(&mut self.rng) as u32
    }

    pub(crate) fn wake(&self, tx: &mut Tx) {
        if let Some(at) = self.client.next_wake() {
            tx.wake_after(Duration::from_millis(at.saturating_sub(self.now())));
        }
    }

    pub fn on_link(&mut self, event: LinkEvent, tx: &mut Tx) {
        let prior = keys::entry_location(self, tx);
        let requests = keys::request_location(self, tx);
        let before = self.client.fleet().cursor();
        let was_resyncing = self.client.fleet().awaiting_snapshot;
        self.client.on_link(event, self.now());
        if self.client.telegram_delivery().is_empty() {
            self.delivery_open = false;
        }
        let fleet = self.client.fleet();
        let fleet_changed = before != fleet.cursor() || was_resyncing != fleet.awaiting_snapshot;
        if before != fleet.cursor() || (was_resyncing && !fleet.awaiting_snapshot) {
            self.tree = self.client.tree();
            if !self.client.fleet().awaiting_snapshot {
                self.reconcile_selection(tx);
                self.reconcile_sidebar_domain();
            }
        }
        if fleet_changed {
            keys::reconcile_entries(self, tx, prior);
            keys::reconcile_requests(self, tx, requests);
            // A draft lives while its card is open (TASK-107).
            let fleet = self.client.fleet();
            let open: Vec<(String, usize)> = fleet
                .interactions
                .values()
                .filter(|i| i.state == InteractionState::Open)
                .filter_map(|i| match &i.body {
                    cctg_client_core::protocol_fleet::Body::Question { questions, .. } => {
                        Some((i.key.0.clone(), questions.len()))
                    }
                    _ => None,
                })
                .collect();
            let open_keys: HashSet<&str> = open.iter().map(|(key, _)| key.as_str()).collect();
            self.questions
                .retain(|key, _| open_keys.contains(key.as_str()));
            for (key, count) in open {
                self.questions
                    .entry(key)
                    .or_insert_with(|| QuestionDraft::new(count));
            }
        }
        self.refresh_rows(tx);
        self.sync_attachments(tx);
        self.wake(tx);
    }

    pub fn command(&mut self, command: Command, tx: &mut Tx) {
        if matches!(command, Command::Forget | Command::Join { .. }) {
            self.visit = Default::default();
            self.delivery_open = false;
            self.hubs_open = false;
            self.composer.clear();
            self.recovery.clear();
            self.open = None;
            self.tree.clear();
            self.expanded.clear();
            self.collapsed_domains.clear();
            self.children_open.clear();
            self.tree_cursor = None;
            self.selected = None;
            self.child = None;
            self.diff = None;
            self.cursor = None;
            self.route = Route::Fleet;
            self.region = Region::Tree;
            self.filter = fleet::Filter::All;
            self.search.clear();
            self.sidebar_domain = None;
            self.staged = None;
            self.attach_notice = None;
            self.attachment_notice = None;
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.pending_attachment_save = None;
            }
            self.cold_restore = None;
            self.selected_root = None;
            self.position = None;
            self.generation = None;
            self.reset_sampler(None);
            self.prefs.clear();
        }
        let jitter = self.jitter();
        self.client.command(command, self.now(), jitter);
        self.refresh_rows(tx);
        self.wake(tx);
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn link_edited(&mut self, _: &mut Tx) {
        if !self.ws_edited {
            let page = driver::page_ws();
            let url = parse_link(&self.join_draft.text)
                .ok()
                .and_then(|link| link.ws_default(page.as_deref()))
                .filter(|url| cctg_client_core::check_ws(url).is_ok())
                .or(page);
            self.ws_draft = TextEdit::new(url.unwrap_or_default());
        }
    }

    pub(crate) fn use_link(&mut self, tx: &mut Tx) {
        if matches!(self.client.phase(), Phase::Redeeming) {
            return;
        }
        let parsed = parse_link(&self.join_draft.text);
        let link = match parsed {
            Ok(link) => link,
            Err(e) => {
                self.form_error = Some(link_error(e));
                return;
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let ws = {
            match link.for_desktop() {
                Err(e) => {
                    self.form_error = Some(link_error(e));
                    return;
                }
                Ok(target)
                    if target
                        .pin
                        .as_deref()
                        .is_some_and(|p| cctg_pin::CertPin::parse(p).is_none()) =>
                {
                    self.form_error = Some("В ссылке неверный pin");
                    return;
                }
                Ok(_) => None,
            }
        };
        #[cfg(target_arch = "wasm32")]
        let ws = {
            let draft = self.ws_draft.text.trim();
            let page = driver::page_ws();
            let url = if self.ws_edited && !draft.is_empty() {
                Some(draft.to_owned())
            } else {
                link.ws_default(page.as_deref())
            };
            let Some(url) = url else {
                self.form_error = Some("Укажите адрес WebSocket");
                return;
            };
            if let Err(e) = cctg_client_core::check_ws(&url) {
                self.form_error = Some(link_error(e));
                return;
            }
            self.ws_draft = TextEdit::new(url.clone());
            Some(url)
        };
        let name = self.name_draft.text.trim();
        let name = if name.is_empty() {
            driver::default_name()
        } else {
            name.to_owned()
        };
        self.join_draft.clear();
        self.form_error = None;
        self.editing_join = false;
        self.command(Command::Join { link, name, ws }, tx);
    }

    pub(crate) fn slot(&self, id: u32) -> Option<&SlotNode> {
        self.tree
            .iter()
            .flat_map(|h| &h.folders)
            .flat_map(|f| &f.slots)
            .find(|slot| slot.slot == id)
    }

    /// The hub takes actions from this client (TASK-107); an old hub
    /// stays read-only.
    pub(crate) fn actions_capable(&self) -> bool {
        matches!(self.client.phase(), Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_ACTIONS))
    }

    /// The session the composer writes to: the open slot's live root.
    pub(crate) fn composer_session(&self) -> Option<String> {
        if !self.actions_capable() {
            return None;
        }
        let slot = self.selected.and_then(|id| self.slot(id))?;
        let root = fleet::root(self.client.fleet(), slot)?;
        (!root.ended).then(|| root.id.clone())
    }

    /// The composer's paste hook (TASK-113): an image on the clipboard
    /// becomes a staged attachment named by the paste's local time; a paste
    /// without an image falls through to the plain text paste (`false`). An
    /// image that cannot be staged leaves a fixed local notice and still
    /// lets the paste's text in (`false` again).
    pub(crate) fn composer_paste(&mut self, content: &rune::ClipboardContent, tx: &mut Tx) -> bool {
        let Some(image) = content.image() else {
            return false;
        };
        let notice = match self.composer_session() {
            None => Some("Прикрепить можно к живой сессии."),
            Some(_) if !self.client.files_capable() => Some("Этот hub не принимает файлы."),
            Some(_) if image.png().len() as u64 > cctg_client_core::proto::MAX_FRONT_FILE => {
                Some("Картинка больше 50 МиБ: такую через клиент не отправить.")
            }
            Some(_) => None,
        };
        if let Some(notice) = notice {
            self.attach_notice = Some(notice.to_owned());
            self.wake(tx);
            return false;
        }
        let Some(root) = self.composer_session() else {
            return false;
        };
        self.staged = Some(Staged {
            root,
            name: crate::timefmt::clipboard_now(),
            png: image.png().to_vec(),
        });
        self.attach_notice = None;
        self.wake(tx);
        true
    }

    pub(crate) fn send_prompt(&mut self, tx: &mut Tx) {
        // A staged image (TASK-113) sends as a file with the composer text
        // as its caption; an image-only send is valid, so the stage branches
        // BEFORE the empty-text check.
        if let Some(staged) = self.staged.take() {
            let Some(root) = self.composer_session().filter(|root| *root == staged.root) else {
                // Navigation or a replaced root: never silently convert a
                // failed attachment send into a text submit.
                self.attach_notice =
                    Some("Сессия сменилась: картинка снята, вставьте её ещё раз.".into());
                self.wake(tx);
                return;
            };
            let refusal = if !self.client.files_capable() {
                Some("Этот hub не принимает файлы.")
            } else if self.client.uploading() {
                Some("Дождитесь конца текущей загрузки файла.")
            } else {
                None
            };
            if let Some(refusal) = refusal {
                self.staged = Some(staged);
                self.attach_notice = Some(refusal.to_owned());
                self.wake(tx);
                return;
            }
            let caption = self.composer.text.trim().to_owned();
            self.command(
                Command::SendFile {
                    session: root,
                    name: staged.name.clone(),
                    bytes: staged.png.clone(),
                    caption,
                },
                tx,
            );
            if self.client.uploading() {
                // Admitted (the upload went false→true across the call):
                // the stage and the caption are consumed, and the previous
                // attempt's refusal notice is stale.
                self.composer.clear();
                self.attach_notice = None;
            } else {
                // Refused locally (a full outbox): keep the draft and the
                // stage; nothing was sent.
                self.staged = Some(staged);
                self.attach_notice = Some("Файл не отправлен: попробуйте ещё раз.".into());
                self.wake(tx);
            }
            return;
        }
        let Some(session) = self.composer_session() else {
            return;
        };
        let text = self.composer.text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.composer.clear();
        // The correlation token of the local echo (TASK-112): fresh per
        // submit, reused by the outbox's resend of the same op.
        let echo = Some(echo_token());
        self.command(
            Command::Submit {
                session,
                text,
                echo,
            },
            tx,
        );
    }

    /// The selected root session whose attachments are shown now: the
    /// session route of a top-level root feed, never Fleet, a nested/child
    /// feed or a historical preview.
    pub(crate) fn attachment_root(&self) -> Option<String> {
        if self.route != Route::Session || self.preview().is_some() {
            return None;
        }
        let key = self.open.as_ref()?;
        if key.agent.is_some() {
            return None;
        }
        let slot = self.slot(self.selected?)?;
        let root = self.root_key(slot)?;
        (root.session == key.session).then_some(key.session.clone())
    }

    fn sync_attachments(&mut self, tx: &mut Tx) {
        if self.join_screen() {
            return;
        }
        let desired = self.attachment_root();
        let current = self.client.selected_attachment_session().map(str::to_owned);
        if desired == current {
            return;
        }
        // A save notice belongs to the root that produced it (TASK-128).
        self.attachment_notice = None;
        #[cfg(target_arch = "wasm32")]
        driver::clear_downloads();
        match desired {
            Some(session) if self.client.attachments_capable() => {
                self.command(Command::WatchAttachments { session }, tx);
            }
            Some(_) => {}
            None if current.is_some() => {
                self.command(Command::UnwatchAttachments, tx);
            }
            None => {}
        }
    }

    pub(crate) fn download_attachment(&mut self, session: String, id: String, tx: &mut Tx) {
        if self.attachment_root().as_deref() != Some(session.as_str()) {
            return;
        }
        let _ = self.client.take_attachment_result(&id);
        self.attachment_notice = None;
        self.command(Command::DownloadAttachment { session, id }, tx);
    }

    pub(crate) fn cancel_download(&mut self, tx: &mut Tx) {
        self.command(Command::CancelAttachmentDownload, tx);
    }

    /// A save is an explicit user action on a finished download (TASK-128).
    pub(crate) fn save_attachment(&mut self, session: String, id: String, tx: &mut Tx) {
        if self.attachment_root().as_deref() != Some(session.as_str()) {
            return;
        }
        let Some(outcome) = self.client.take_attachment_result(&id) else {
            return;
        };
        match outcome {
            AttachmentOutcome::Ready {
                id: ready,
                name,
                bytes,
            } if ready == id => {
                #[cfg(target_arch = "wasm32")]
                {
                    self.attachment_notice =
                        Some(match driver::download_attachment(&name, &bytes) {
                            Ok(()) => "Передано браузеру.".to_owned(),
                            Err(()) => "Не удалось передать файл браузеру.".to_owned(),
                        });
                    tx.wake_after(Duration::ZERO);
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.pending_attachment_save = Some(PendingAttachmentSave {
                        session: session.clone(),
                        id: ready.clone(),
                        bytes,
                    });
                    let dialog = rune::FileDialogOptions {
                        title: "Сохранить файл".into(),
                        file_name: Some(name),
                        ..Default::default()
                    };
                    let session = session.clone();
                    tx.save_file(dialog, move |s: &mut State, result, tx| {
                        s.finish_save_dialog(&session, &ready, result, tx);
                    });
                }
            }
            _ => {}
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn finish_save_dialog(
        &mut self,
        session: &str,
        id: &str,
        result: rune::FileDialogResult,
        tx: &mut Tx,
    ) {
        let Some(pending) = self.pending_attachment_save.take() else {
            return;
        };
        if pending.session != session || pending.id != id {
            return;
        }
        if self.attachment_root().as_deref() != Some(session) {
            self.attachment_notice = Some("Сессия сменилась, файл не сохранён.".into());
            self.wake(tx);
            return;
        }
        match result {
            Ok(Some(path)) => self.save_attachment_to(path, pending, tx),
            Ok(None) => {}
            Err(_) => {
                self.attachment_notice = Some("Не удалось открыть выбор места.".into());
                self.wake(tx);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_attachment_to(
        &mut self,
        path: std::path::PathBuf,
        pending: PendingAttachmentSave,
        tx: &mut Tx,
    ) {
        let Some(handle) = self.app_handle.clone() else {
            let written = write_new_file(&path, &pending.bytes);
            self.attachment_written(written, tx);
            return;
        };
        let bytes = pending.bytes;
        let posted = std::thread::Builder::new()
            .name("cctg-attachment-save".into())
            .spawn(move || {
                let written = write_new_file(&path, &bytes);
                handle.update(move |s: &mut State, tx| s.attachment_written(written, tx));
            });
        if posted.is_err() {
            self.attachment_notice = Some("Не удалось сохранить файл.".into());
            self.wake(tx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn attachment_written(&mut self, result: std::io::Result<()>, tx: &mut Tx) {
        self.attachment_notice = Some(match result {
            Ok(()) => "Файл сохранён.".into(),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                "Файл не сохранён: место уже занято.".into()
            }
            Err(_) => "Не удалось сохранить файл.".into(),
        });
        self.wake(tx);
    }

    /// A picked file goes to `session` (TASK-112, native only): the
    /// session is re-checked (the user may have switched tabs while the
    /// dialog was up), the file is read OFF the UI thread — a network or
    /// cloud drive can stall a read for as long as it likes, and the byte
    /// cap bounds memory, not time — and the completion re-checks the
    /// session again. Local failures land in `attach_notice`; the caption
    /// is kept.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn attach_file(&mut self, session: String, path: std::path::PathBuf, tx: &mut Tx) {
        self.attach_notice = None;
        if self.staged.is_some() {
            // The dialog was up while an image was pasted (TASK-113): the
            // picker never overwrites a stage.
            self.attach_notice = Some("Сначала отправьте или уберите вставленную картинку.".into());
            self.wake(tx);
            return;
        }
        if self.composer_session().as_deref() != Some(session.as_str()) {
            self.attach_notice =
                Some("Сессия сменилась, пока выбирали файл: отправьте его ещё раз.".into());
            self.wake(tx);
            return;
        }
        let Some(handle) = self.app_handle.clone() else {
            // Headless: no app host to post to, read inline.
            let read = read_capped(&path);
            self.attach_read(session, path, read, tx);
            return;
        };
        let posted = std::thread::Builder::new()
            .name("cctg-attach".into())
            .spawn(move || {
                let read = read_capped(&path);
                handle.update(move |s: &mut State, tx| {
                    s.attach_read(session, path, read, tx);
                });
            });
        if let Err(error) = posted {
            self.attach_notice = Some(format!("Не удалось прочитать файл: {error}"));
            self.wake(tx);
        }
    }

    /// The worker's answer (TASK-112): the session is re-checked — the
    /// user may have switched tabs during the read — then the caption goes
    /// with the file. Public for the headless tests, which drive the seam
    /// directly (no dialog there).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn attach_read(
        &mut self,
        session: String,
        path: std::path::PathBuf,
        read: Result<Vec<u8>, String>,
        tx: &mut Tx,
    ) {
        if self.staged.is_some() {
            // An image was pasted while the file was read (TASK-113):
            // refuse BEFORE the completion takes the caption.
            self.attach_notice = Some("Сначала отправьте или уберите вставленную картинку.".into());
            self.wake(tx);
            return;
        }
        if self.composer_session().as_deref() != Some(session.as_str()) {
            self.attach_notice =
                Some("Сессия сменилась, пока читали файл: отправьте его ещё раз.".into());
            self.wake(tx);
            return;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let bytes = match read {
            Ok(bytes) if bytes.len() as u64 <= cctg_client_core::proto::MAX_FRONT_FILE => bytes,
            Ok(_) => {
                self.attach_notice =
                    Some("Файл больше 50 МиБ: такой через клиент не отправить.".into());
                self.wake(tx);
                return;
            }
            Err(error) => {
                self.attach_notice = Some(format!("Не удалось прочитать файл: {error}"));
                self.wake(tx);
                return;
            }
        };
        if self.client.uploading() {
            // A pasted image (or another file) is mid-upload (TASK-113):
            // refuse BEFORE the completion takes the caption, so the draft
            // survives for a retry after the upload's ack.
            self.attach_notice = Some("Дождитесь конца текущей загрузки файла.".into());
            self.wake(tx);
            return;
        }
        let caption = self.composer.text.trim().to_owned();
        self.command(
            Command::SendFile {
                session,
                name,
                bytes,
                caption,
            },
            tx,
        );
        if self.client.uploading() {
            // Admitted: the caption went with the file, and the previous
            // attempt's refusal notice is stale.
            self.composer.clear();
            self.attach_notice = None;
        } else {
            // Refused locally (a full outbox): keep the draft; nothing was
            // sent.
            self.attach_notice = Some("Файл не отправлен: попробуйте ещё раз.".into());
            self.wake(tx);
        }
    }

    pub(crate) fn decide(&mut self, key: InteractionKey, behavior: Behavior, tx: &mut Tx) {
        self.command(Command::Decide { key, behavior }, tx);
    }

    pub(crate) fn answer_terminal(&mut self, key: InteractionKey, tx: &mut Tx) {
        self.command(
            Command::Answer {
                key,
                reply: QuestionReply::Terminal,
            },
            tx,
        );
    }

    pub(crate) fn answer_questions(&mut self, key: InteractionKey, tx: &mut Tx) {
        let Some(draft) = self.questions.get(&key.0) else {
            return;
        };
        let reply = QuestionReply::Answers(draft.answers());
        self.command(Command::Answer { key, reply }, tx);
    }

    /// The draft of one question card, created on the first touch.
    pub(crate) fn question_draft(
        &mut self,
        key: &InteractionKey,
        count: usize,
    ) -> &mut QuestionDraft {
        let draft = self
            .questions
            .entry(key.0.clone())
            .or_insert_with(|| QuestionDraft::new(count));
        if draft.answers.len() < count {
            draft.answers.resize_with(count, DraftAnswer::default);
        }
        draft
    }

    /// The newest outbox entry of a kind, for the feedback line of a card
    /// or the composer.
    pub(crate) fn latest_op(&self, matches: impl Fn(&OpKind) -> bool) -> Option<OpView> {
        self.client
            .outbox()
            .into_iter()
            .rev()
            .find(|op| matches(&op.kind))
    }

    /// A hub selection lives while some slot still carries its domain
    /// (TASK-113); an authoritative fleet update that removes the last one
    /// resets the sidebar to «Все хабы».
    fn reconcile_sidebar_domain(&mut self) {
        let Some(key) = &self.sidebar_domain else {
            return;
        };
        let present = self
            .tree
            .iter()
            .flat_map(|host| &host.folders)
            .flat_map(|folder| &folder.slots)
            .any(|slot| {
                slot.domain
                    .as_ref()
                    .is_some_and(|domain| &domain.key == key)
            });
        if !present {
            self.sidebar_domain = None;
        }
    }

    fn reconcile_selection(&mut self, tx: &mut Tx) {
        if let Some(restore) = self.cold_restore.take() {
            match restore {
                Restore::Legacy(id) if self.slot(id).is_some() => self.open_slot(id, tx),
                Restore::Exact(view)
                    if self.slot(view.slot).is_some_and(|slot| match &view.feed {
                        None => slot.session.is_none(),
                        Some(feed) => self.root_key(slot).is_some_and(|root| {
                            root == *feed
                                || slot.children.iter().any(|child| {
                                    tree::child_key(slot, child).as_ref() == Some(feed)
                                })
                        }),
                    }) =>
                {
                    self.select(view.slot, view.feed, view.position, tx);
                    self.route = Route::Session;
                    self.region = Region::Feed;
                }
                _ => self.prefs.save(None),
            }
            return;
        }
        let Some(id) = self.selected else { return };
        let Some(slot) = self.slot(id) else { return };
        if self.route == Route::Session
            && slot.session != self.selected_root
            && let Some(key) = self.root_key(slot)
        {
            self.select(id, Some(key), None, tx);
            if tx.focused() == Some(keys::FEED) {
                tx.focus(keys::FEED, true);
            }
        }
    }

    fn root_key(&self, slot: &SlotNode) -> Option<FeedKey> {
        fleet::root(self.client.fleet(), slot).map(|s| FeedKey {
            session: s.id.clone(),
            agent: None,
        })
    }

    pub fn open_slot(&mut self, slot: u32, tx: &mut Tx) {
        let Some(node) = self.slot(slot) else { return };
        let key = self.root_key(node);
        if key.is_none() && node.session.is_some() {
            return;
        }
        self.open_feed(slot, key, tx);
        self.tree_cursor = Some(keys::slot_focus_key(self.route, slot));
    }

    pub(crate) fn open_feed(&mut self, slot: u32, key: Option<FeedKey>, tx: &mut Tx) {
        self.set_route(Route::Session, Region::Feed, tx);
        if self.selected != Some(slot) || self.open != key {
            self.select(slot, key, None, tx);
        }
    }

    fn select(&mut self, slot: u32, key: Option<FeedKey>, position: Option<Position>, tx: &mut Tx) {
        self.client.cancel_preview();
        self.visit = Default::default();
        self.hubs_open = false;
        self.selected = Some(slot);
        self.selected_root = self
            .slot(slot)
            .and_then(|slot| self.root_key(slot))
            .map(|key| key.session);
        self.open = key.clone();
        self.child = None;
        self.diff = None;
        self.cursor = None;
        self.position = position;
        self.generation = None;
        self.reset_sampler(position.or(Some(Position::Tail)));
        self.save_view();
        if let Some(key) = key {
            self.command(Command::Open(key), tx);
        } else {
            self.refresh_rows(tx);
        }
        self.sync_attachments(tx);
    }

    pub(crate) fn viewport_measured(&mut self, rect: [f32; 4]) {
        if self
            .scroll
            .viewport
            .is_some_and(|old| old[2..] != rect[2..])
            && self.scroll.pending.is_none()
            && !self.revealing()
            && self.preview().is_none()
        {
            self.scroll.pending = self
                .scroll
                .seen
                .map(|(p, _)| p)
                .or(self.position)
                .map(PendingRestore::new);
        }
        self.scroll.viewport = Some(rect);
    }

    pub(crate) fn suspend_feed(&mut self, tx: &mut Tx) {
        if self.route == Route::Session
            && self.scroll.pending.is_none()
            && let Some(position) = self.sample_position()
            && self.position != Some(position)
        {
            self.position = Some(position);
            self.save_view();
        }
        if self.preview().is_some() {
            self.client.cancel_preview();
            self.refresh_rows(tx);
        }
        self.hubs_open = false;
        self.visit = Default::default();
        self.reset_sampler(self.position.or(Some(Position::Tail)));
        self.sync_attachments(tx);
    }

    pub(crate) fn set_route(&mut self, route: Route, region: Region, tx: &mut Tx) {
        if self.route != route {
            self.suspend_feed(tx);
            self.details_open = false;
            if let Some(key) = &mut self.tree_cursor {
                let base = key.strip_prefix("sidebar-").unwrap_or(key.as_str());
                *key = if route == Route::Fleet {
                    base.to_owned()
                } else {
                    format!("sidebar-{base}")
                };
            }
        }
        self.route = route;
        self.region = region;
        if route == Route::Session {
            self.sync_visit(tx);
        }
        self.sync_attachments(tx);
    }

    fn reset_sampler(&mut self, position: Option<Position>) {
        self.scroll = ScrollMemory {
            mount: self.scroll.mount.wrapping_add(1),
            pending: position.map(PendingRestore::new),
            ..Default::default()
        };
    }

    fn save_view(&mut self) {
        let view = self.selected.map(|slot| View {
            slot,
            feed: self.open.clone(),
            detail: self.detail,
            position: self.position,
        });
        self.prefs.save(view.as_ref());
    }

    pub(crate) fn older(&mut self, tx: &mut Tx) {
        if self.preview().is_none()
            && let Some(key) = self.open.clone()
        {
            self.command(Command::Older(key), tx);
        }
    }

    pub(crate) fn toggle_detail(&mut self, tx: &mut Tx) {
        self.detail = if self.detail == Detail::Brief {
            Detail::Full
        } else {
            Detail::Brief
        };
        let position = self.sample_position().or(self.position);
        self.prefs.set_detail(self.detail);
        if self.cold_restore.is_none() && self.selected.is_some() {
            self.save_view();
        }
        if self.preview().is_none() && !self.revealing() {
            self.scroll.pending = position.map(PendingRestore::new);
        }
        self.scroll.seen = None;
        self.refresh_rows(tx);
        tx.wake_after(Duration::ZERO);
    }

    pub(crate) fn toggle_diff_mode(&mut self) {
        self.diff_mode = if self.diff_mode == DiffMode::Unified {
            DiffMode::Split
        } else {
            DiffMode::Unified
        };
        if let Some((_, diff)) = &mut self.diff {
            diff.set_mode(self.diff_mode);
        }
    }

    pub(crate) fn activate_row(&mut self, index: usize, tx: &mut Tx) {
        if self.preview().is_some() {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let Row::Call {
            id, child, diffs, ..
        } = row
        else {
            return;
        };
        if let Some(agent) = child {
            if self.child.as_ref().is_some_and(|(open, _)| open == id) {
                self.child = None;
            } else if let Some(top) = &self.open {
                let key = FeedKey {
                    session: top.session.clone(),
                    agent: Some(agent.clone()),
                };
                self.child = Some((id.clone(), key.clone()));
                self.command(Command::Open(key), tx);
            }
        } else if !diffs.is_empty() {
            if self.diff.as_ref().is_some_and(|(open, _)| open == id) {
                self.diff = None;
            } else {
                let mut diff = DiffState::new(
                    diffs
                        .iter()
                        .map(|d| {
                            FileDiff::from_texts(&d.path, d.old.as_deref().unwrap_or(""), &d.new)
                        })
                        .collect(),
                );
                diff.set_wrap(true);
                diff.set_mode(self.diff_mode);
                self.diff = Some((id.clone(), diff));
            }
        }
        self.sync_attachments(tx);
    }

    fn refresh_rows(&mut self, tx: &mut Tx) {
        self.totals = fleet::Totals::collect(self);
        self.sync_visit(tx);
        let preview = self.preview().is_some();
        let feed = self
            .open
            .as_ref()
            .and_then(|key| self.client.feeds().window(key));
        if let Some(feed) = feed {
            let projection = feed.projected_rows(self.detail);
            let generation = feed.generation();
            let old = if preview {
                None
            } else {
                self.generation.replace(generation)
            };
            if old.is_some_and(|old| old != generation) {
                self.visit = Default::default();
                self.sync_visit(tx);
                self.position = None;
                self.reset_sampler(Some(Position::Tail));
                if tx.focused() == Some(keys::FEED) {
                    tx.focus(keys::FEED, true);
                }
                self.save_view();
            }
            if !Arc::ptr_eq(&projection.rows, &self.rows) {
                self.project(&projection);
                let key = self.open.as_ref().expect("projected feed");
                let session = row_key_segment(&key.session);
                let agent = key.agent.as_deref().map(row_key_segment);
                let scope = if preview {
                    format!("preview-{generation}:{session}")
                } else if let Some(agent) = agent {
                    format!("msg-{generation}:{session}:agent:{agent}")
                } else {
                    format!("msg-{generation}:{session}:root")
                };
                self.row_keys = projection
                    .ids
                    .iter()
                    .map(|id| match id {
                        RowId::Item { offset, index } => format!("{scope}:{offset}:{index}"),
                        RowId::InProgress => format!("{scope}:pending"),
                    })
                    .collect();
                self.rows = projection.rows;
                self.row_ids = projection.ids;
                if self
                    .cursor
                    .as_ref()
                    .is_some_and(|key| !self.row_keys.contains(key))
                {
                    self.cursor = None;
                }
            }
        } else if !self.rows.is_empty() {
            self.rows = Arc::from([]);
            self.row_ids = Arc::from([]);
            self.row_keys.clear();
            self.cursor = None;
        }
    }

    fn sample_position(&self) -> Option<Position> {
        if self.preview().is_some() || self.revealing() {
            return None;
        }
        let [_, top, _, height] = self.scroll.viewport?;
        let pos = self.scroll.pos.get()?;
        if height <= 0.0 || pos.viewport[1] <= 0.0 || self.scroll.visible.is_empty() {
            return None;
        }
        let feed = self.client.feeds().get(self.open.as_ref()?)?;
        // Rune's range is estimated while a virtual window is being remeasured.
        // Use the actual intersections of the nearby mounted row rectangles.
        for i in self.scroll.nearby() {
            let Some(RowId::Item { offset, index }) = self.row_ids.get(i) else {
                continue;
            };
            let Some([_, y, _, h]) = self
                .row_keys
                .get(i)
                .and_then(|k| self.scroll.rects.get(k))
                .copied()
            else {
                continue;
            };
            if y + h <= top || y >= top + height || h <= 0.0 {
                continue;
            }
            return Some(if pos.max[1] - pos.offset[1] <= 2.0 {
                Position::Tail
            } else {
                Position::Row {
                    offset: *offset,
                    index: *index,
                    inset: (top - y).max(0.0),
                    low: feed.low,
                    high: feed.high,
                }
            });
        }
        None
    }

    fn restore_position(&mut self, tx: &mut Tx) -> bool {
        let Some(mut pending) = self.scroll.pending else {
            return false;
        };
        let position = pending.position;
        let Some([_, top, _, height]) = self.scroll.viewport else {
            return true;
        };
        let Some(pos) = self.scroll.pos.get() else {
            return true;
        };
        let Some(feed) = self.open.as_ref().and_then(|k| self.client.feeds().get(k)) else {
            return true;
        };
        if height <= 0.0 || self.rows.is_empty() {
            return true;
        }
        if let Position::Row {
            offset,
            index,
            inset,
            low,
            high,
        } = position
            && feed.items.contains_key(&(offset, index))
        {
            let items = self
                .row_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| match *id {
                    RowId::Item { offset, index } if (low..=high).contains(&offset) => {
                        Some(((offset, index), i))
                    }
                    _ => None,
                });
            let target = items
                .clone()
                .filter(|(id, _)| *id >= (offset, index))
                .min_by_key(|(id, _)| *id)
                .or_else(|| items.max_by_key(|(id, _)| *id));
            if let Some((id, i)) = target {
                let key = &self.row_keys[i];
                if let Some([_, y, _, h]) = self.scroll.rects.get(key) {
                    let inset = if id == (offset, index) {
                        inset.min((h - 1.0).max(0.0))
                    } else {
                        0.0
                    };
                    let target = (pos.offset[1] + y - top + inset).clamp(0.0, pos.max[1]);
                    let measurement = [pos.offset[1], pos.max[1], *y, *h];
                    // Scroll and layout notifications arrive in different phases. After a
                    // virtual reveal, wait for the offset, extent and row rect to settle.
                    if pending.measurement != Some(measurement) {
                        pending.measurement = Some(measurement);
                        self.scroll.pending = Some(pending);
                    } else if (target - pos.offset[1]).abs() <= 0.75 || pending.attempts >= 8 {
                        self.scroll.pending = None;
                    } else {
                        tx.scroll_to_instant(keys::FEED, 0.0, target);
                        pending.measurement = None;
                        pending.attempts += 1;
                        self.scroll.pending = Some(pending);
                    }
                    tx.wake_after(Duration::from_millis(16));
                    return true;
                }
                if pending.attempts < 8 {
                    if pending.attempts == 0 || pending.attempts == 4 {
                        tx.scroll_into_view_in(keys::FEED, key.clone());
                    }
                    pending.attempts += 1;
                    pending.measurement = None;
                    self.scroll.pending = Some(pending);
                    tx.wake_after(Duration::from_millis(16));
                    return true;
                }
            }
        }
        tx.scroll_to_bottom_instant(keys::FEED);
        self.scroll.pending = None;
        tx.wake_after(Duration::ZERO);
        true
    }
}

/// The picked file, at most one byte over the wire's limit (TASK-112): the
/// caller tells "too big" from the rest; runs on the attach worker.
#[cfg(not(target_arch = "wasm32"))]
fn write_new_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    write_new_file_with(path, |file| {
        file.write_all(bytes).and_then(|()| file.flush())
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn write_new_file_with(
    path: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(path)?;
    let written = write(&mut file);
    drop(file);
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}

fn read_capped(path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let limit = cctg_client_core::proto::MAX_FRONT_FILE;
    std::fs::File::open(path)
        .map_err(|error| error.to_string())
        .and_then(|file| {
            let mut bytes = Vec::new();
            file.take(limit + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
            Ok(bytes)
        })
}

// Row keys also serve as path selectors for Rune, so escape separators.
fn row_key_segment(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace(':', "%3A")
}

fn xorshift(rng: &mut u64) -> u64 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    *rng
}

pub(crate) fn poll(s: &mut State, t: f64, tx: &mut Tx) -> bool {
    let rev = s.client.rev();
    let now = s.now();
    if s.client.next_wake().is_some_and(|at| now >= at) {
        let jitter = s.jitter();
        s.client.on_tick(now, jitter);
        s.refresh_rows(tx);
    }
    s.wake(tx);
    let session = s.route == Route::Session && !s.join_screen() && !s.confirm_forget;
    let jumping = s.revealing();
    let redraw = session && s.reveal(tx);
    let restoring = session && !jumping && s.preview().is_none() && s.restore_position(tx);
    s.sample_answers(t, jumping || restoring, tx);
    if session
        && !jumping
        && !restoring
        && let Some(position) = s.sample_position()
    {
        if s.position == Some(position) {
            s.scroll.seen = None;
        } else {
            match s.scroll.seen {
                Some((seen, since)) if seen == position => {
                    if t >= since + 0.5 {
                        s.position = Some(position);
                        s.save_view();
                        s.scroll.seen = None;
                    } else {
                        tx.wake_at(since + 0.5);
                    }
                }
                _ => {
                    s.scroll.seen = Some((position, t));
                    tx.wake_at(t + 0.5);
                }
            }
        }
    }
    let nearby = s.scroll.nearby();
    s.scroll
        .rects
        .retain(|key, _| nearby.clone().any(|i| s.row_keys.get(i) == Some(key)));
    redraw || s.client.rev() != rev
}

fn link_error(error: LinkError) -> &'static str {
    match error {
        LinkError::BadLink => "Вставьте ссылку из /join client",
        LinkError::Version => "Эта версия ссылки не поддерживается",
        LinkError::NoPin => "Ссылка без pin годится только для этой машины",
        LinkError::InsecureWs => "Нужен адрес wss://",
    }
}

/// A fresh echo token (TASK-112): 16 lowercase hex digits, unique per
/// submit of this run (a process-random hasher over a counter, mixed with
/// the clock on native and `Math.random` on the web). Not a secret.
fn echo_token() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    #[cfg(not(target_arch = "wasm32"))]
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default(),
    );
    #[cfg(target_arch = "wasm32")]
    hasher.write_u64((js_sys::Math::random() * f64::from(u32::MAX)) as u64);
    format!("{:016x}", hasher.finish())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod attachment_save_tests {
    use super::{write_new_file, write_new_file_with};

    #[test]
    fn saving_never_overwrites_and_cleans_a_partial_file() {
        let dir =
            std::env::temp_dir().join(format!("cctg-desktop-save-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.md");
        write_new_file(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(
            write_new_file(&path, b"second").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        // A missing parent is an error and leaves nothing behind.
        let missing = dir.join("no").join("x");
        assert!(write_new_file(&missing, b"x").is_err());
        assert!(!missing.exists());
        // A write that fails after creating the file removes its own file.
        let partial = dir.join("partial.md");
        let failed = write_new_file_with(&partial, |file| {
            use std::io::Write;
            file.write_all(b"half")?;
            Err(std::io::Error::other("simulated"))
        });
        assert!(failed.is_err());
        assert!(!partial.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
