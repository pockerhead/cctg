//! The status message of a slot (TASK-029): one message per slot, the last
//! one of its topic (TASK-062: not pinned; the slots actor moves it below
//! what comes after it), edited as the slot's current session works. Its
//! first line is
//! what the session does now, as an emoji and a few words; the second line
//! the numbers of Claude Code's status line (model, effort, context and rate
//! limit percentages). While the session works, no permission prompt of it
//! waits and its agent can press keys in its console, the message carries ⏹
//! (Esc, with a confirming second press). Esc at an open permission prompt
//! answers the prompt instead of stopping the turn, so ⏹ is never offered
//! then.
//!
//! In the owner's private view the message also carries, in a row of its
//! own, the share button (TASK-064): «👥 В группу» shares the slot to the
//! group, «🙈 Убрать из группы» asks for a confirming second press, like ⏹,
//! and then takes it out. Its twins in the group never carry it
//! ([`for_mirror`]).
//!
//! While Claude Code compacts the context (TASK-053) the first line says so,
//! with the minutes it takes; the topic gets one silent line when it starts
//! ([`compacting_line`]) and one when it is done ([`compacted_line`]).
//!
//! This module is the pure part: what a session does ([`Activity`], from
//! hooks, the stream and written keys), how that reads ([`render`]) and the
//! buttons. The slots actor owns the message, its edits and the presses.

use std::collections::VecDeque;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::permissions;
use crate::background::TaskView;
use crate::wire::{BackgroundKind, SecondWindow};
use transcript::telegram_len;

/// A first ⏹ press waits this long for the confirming second one, counted
/// again from when Telegram shows the question (its edit may wait for the
/// group's edit budget).
pub const CONFIRM_FOR: Duration = Duration::from_secs(10);
/// A key the agent was asked to press and has not answered is forgotten
/// after this.
pub const KEY_WAIT: Duration = Duration::from_secs(30);
/// Keys asked and not answered, at most.
pub const MAX_KEY_ASKS: usize = 32;
/// Tool calls shown as running at a time; an older one goes first.
pub(super) const MAX_RUNNING: usize = 16;
/// Longest background task label shown, in UTF-16 units.
pub const MAX_TASK_LABEL: usize = 64;
/// Ended calls remembered, so a start that arrives after its end (the tool
/// hooks run in the background) does not show a finished call.
const MAX_FINISHED: usize = 64;
/// The start of Claude Code's own transcript line after Esc.
pub const INTERRUPT_NOTE: &str = "[Request interrupted by user";

const STOP: &str = "status:stop";
const CONFIRM: &str = "status:confirm";
const UPDATE: &str = "status:update";
const SHARE: &str = "status:share";
const UNSHARE: &str = "status:unshare";
const UNSHARE_CONFIRM: &str = "status:unshare_confirm";
/// Opens the group picker (TASK-069).
const GROUPS: &str = "status:groups";
/// The update button of an outdated-client warning: `update:<session id>`.
const UPDATE_PREFIX: &str = "update:";

pub const ANSWER_CONFIRM: &str = "Нажмите ещё раз, чтобы прервать";
pub const ANSWER_INTERRUPTING: &str = "Прерываю";
pub const ANSWER_IDLE: &str = "Сейчас нечего прерывать";
pub const ANSWER_WAITING: &str = "Сначала ответьте на запрос разрешения или вопрос";
pub const ANSWER_OFFLINE: &str = "Сессия не на связи";
pub const ANSWER_NO_KEYS: &str = "Эта сессия не принимает клавиши из Telegram";
pub const ANSWER_STALE: &str = "Кнопка устарела";
pub const KEY_FAILED_NOTICE: &str = "Не получилось нажать клавишу в терминале сессии.";
/// A frontend `interrupt` of a session with no running turn (TASK-112).
pub const INTERRUPT_IDLE_NOTICE: &str = "Сессия сейчас не работает: прерывать нечего.";
/// An old status message Telegram would not delete (older than 48 hours)
/// becomes this, without buttons (TASK-062): the status is below it.
pub const RETIRED_TEXT: &str = "↓";

pub const UPDATE_BUTTON: &str = "⬆️ Обновить";
pub const OUTDATED_LINE: &str = "⬆️ Клиент cctg устарел";
pub const ANSWER_UPDATING: &str = "Обновляю";
pub const ANSWER_AFTER_TURN: &str = "Идёт ход: обновлю, когда он закончится (⏹ прервёт его)";
pub const ANSWER_UPDATE_RUNNING: &str = "Обновление уже идёт";
pub const ANSWER_CURRENT: &str = "Клиент уже обновлён";
pub const ANSWER_OLD_CLIENT: &str =
    "Этот клиент старше обновлений из Telegram: перезапустите сессию вручную";
pub const UPDATED_NOTICE: &str = "✅ Клиент cctg обновлён.";

pub const SHARE_BUTTON: &str = "👥 В группу";
pub const UNSHARE_BUTTON: &str = "🙈 Убрать из группы";
pub const UNSHARE_CONFIRM_BUTTON: &str = "Точно убрать из группы?";
/// The share button when there are several groups (TASK-069).
pub const GROUPS_BUTTON: &str = "👥 Группы…";
pub const ANSWER_SHARED: &str = "Сессия теперь видна в группе";
pub const ANSWER_ALREADY_SHARED: &str = "Сессия уже в группе";
pub const ANSWER_UNSHARE_CONFIRM: &str =
    "Нажмите ещё раз: тема в группе удалится вместе с сообщениями";
pub const ANSWER_UNSHARED: &str = "Сессия убрана из группы";
pub const ANSWER_NOT_SHARED: &str = "Сессия и так не в группе";
pub const ANSWER_OWNER_ONLY: &str =
    "Добавить в группу или убрать может только владелец, в теме сессии в своей личке с ботом";
pub const ANSWER_SHARE_LATER: &str = "Сейчас нельзя: тема сессии или её тема в группе ещё не готова, повторите через несколько секунд";
/// The client found no newer file of itself (TASK-040). The hub cannot tell
/// whether that machine is its own, so the text covers both (TASK-035).
pub const NO_NEW_BUILD_NOTICE: &str = "На машине этой сессии нет новой сборки cctg. Если hub на этой же машине: cctg deploy, потом «Обновить». Если нет: положите на место файла cctg этой машины сборку того же коммита, что у hub (GitHub Releases, номер сборки в предупреждении), потом «Обновить».";
pub const MANUAL_RESTART_NOTICE: &str = "Нужен перезапуск claude, а сессия запущена не через cctg run (claude-cctg). Выйдите из claude и запустите claude-cctg --resume с id этой сессии.";
pub const DRAFT_NOTICE: &str = "В поле ввода терминала есть неотправленный текст, поэтому /exit не отправлен. Отправьте или сотрите его и нажмите «Обновить» ещё раз.";
pub const UPDATE_WAITS_NOTICE: &str = "⏳ Обновление клиента ждёт конца хода и продолжится само, когда он закончится (⏹ прервёт ход).";
/// An update waits for background agents (TASK-047): the terminal shows the
/// agent view or a working one (asked again after
/// [`super::slots::UPDATE_RETRY`]), or the hub saw a subagent start and not
/// stop yet.
pub const UPDATE_AGENTS_NOTICE: &str = "⏳ Обновление клиента ждёт: работают фоновые агенты или в терминале открыт вид субагента. Продолжится само, когда агенты закончат; вид субагента закройте (вернитесь к main).";
pub const UPDATE_FAILED_NOTICE: &str =
    "Обновить клиент не получилось; подробности в debug-логе claude этой сессии.";
/// The client could not download the hub's release (TASK-050).
pub const DOWNLOAD_FAILED_NOTICE: &str = "Не получилось скачать или поставить сборку cctg релиза hub: нет связи с GitHub Releases, не хватило времени или файл не записался. Старая сборка на месте; нажмите «Обновить» ещё раз позже, подробности в debug-логе claude этой сессии.";
pub const CHECKSUM_NOTICE: &str = "Скачанная сборка cctg не совпала с SHA256SUMS релиза hub и не поставлена. Старая сборка на месте.";
pub const NO_RELEASE_BUILD_NOTICE: &str = "В релизе hub нет сборки cctg для платформы этой машины или она ещё не выложена. Старая сборка на месте. Нажмите «Обновить» ещё раз через несколько минут; если не поможет, поставьте клиент вручную (install.sh --from-source) и нажмите «Обновить».";

/// A status button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// ⏹, first press.
    Stop,
    /// ⏹, the confirming press.
    Confirm,
    /// ⬆️ Обновить.
    Update,
    /// 👥 В группу (TASK-064).
    Share,
    /// 🙈 Убрать из группы, first press.
    Unshare,
    /// 🙈 Убрать из группы, the confirming press.
    UnshareConfirm,
    /// 👥 Группы…: the group picker (TASK-069).
    Groups,
}

/// The status button of `data`; anything else is not one.
pub fn parse_callback(data: &str) -> Option<Press> {
    match data {
        STOP => Some(Press::Stop),
        CONFIRM => Some(Press::Confirm),
        UPDATE => Some(Press::Update),
        SHARE => Some(Press::Share),
        UNSHARE => Some(Press::Unshare),
        UNSHARE_CONFIRM => Some(Press::UnshareConfirm),
        GROUPS => Some(Press::Groups),
        _ => None,
    }
}

/// The keyboard of an outdated-client warning for `session`; `None` when
/// the id does not fit Telegram's 64 bytes of callback data.
pub fn update_keyboard(session: &str) -> Option<Value> {
    let data = format!("{UPDATE_PREFIX}{session}");
    (data.len() <= 64)
        .then(|| json!({ "inline_keyboard": [[{ "text": UPDATE_BUTTON, "callback_data": data }]] }))
}

/// The session of a warning's update button.
pub fn parse_update(data: &str) -> Option<&str> {
    data.strip_prefix(UPDATE_PREFIX)
        .filter(|session| !session.is_empty())
}

/// The warning sent once per hub build to the topic of a session whose agent
/// runs another build. `agent`: its short build, `None` for an agent too
/// old to say.
pub fn outdated_text(agent: Option<&str>, hub: &str) -> String {
    let agent = agent.unwrap_or("старый, без номера сборки");
    format!(
        "⬆️ Клиент cctg в этой сессии устарел: сборка {agent}, у hub {hub}. Сам он не обновится: нажмите «Обновить», когда будет удобно."
    )
}

/// Numbers from Claude Code's status line, as `cctg statusline` sent them.
/// Kept per session in `registry.json`, so a restarted hub still shows them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<u32>,
    /// `seven_day` holds another window than 7 days (TASK-110).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seven_day_window: Option<SecondWindow>,
    /// The numbers came from the usage cache (TASK-110); `true` while the
    /// cache is stale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits_stale: Option<bool>,
}

impl Metrics {
    /// `Opus · high · ctx 50% · 5h 3% · 7d 92%`, the parts that are known.
    /// A Kimi month reads `mo` instead of `7d`; numbers from a stale cache
    /// end with ` · лимиты устарели`.
    fn line(&self) -> String {
        let mut parts: Vec<String> = [&self.model, &self.effort]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let second = match self.seven_day_window {
            Some(SecondWindow::Month) => "mo",
            None => "7d",
        };
        for (label, value) in [
            ("ctx", self.context),
            ("5h", self.five_hour),
            (second, self.seven_day),
        ] {
            if let Some(value) = value {
                parts.push(format!("{label} {value}%"));
            }
        }
        if self.limits_stale == Some(true) && (self.five_hour.is_some() || self.seven_day.is_some())
        {
            parts.push("лимиты устарели".to_owned());
        }
        parts.join(" · ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Running {
    id: String,
    line: String,
}

/// What one top-level session does, as far as the hub knows.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    /// Between a prompt and the end of its turn (`Stop` or an interrupt).
    turn: bool,
    /// Tool calls of the main conversation that started and did not end,
    /// oldest first.
    running: Vec<Running>,
    finished: VecDeque<String>,
    /// Transcript bytes up to which interrupt notes were taken.
    noted_to: u64,
    /// Esc was written into the console during this turn. Not an end: only
    /// `Stop`, an interrupt note, the next prompt or the session's end tell
    /// that the turn is over.
    interrupt_sent: bool,
}

impl Activity {
    /// A prompt went in: a turn starts.
    pub fn prompt(&mut self) {
        self.turn = true;
        self.interrupt_sent = false;
        self.running.clear();
    }

    /// The turn ended (`Stop`, an interrupt note).
    pub fn stop(&mut self) {
        self.turn = false;
        self.interrupt_sent = false;
        self.running.clear();
    }

    /// Esc went into the console: the calls shown are no longer trusted, and
    /// the turn is not known to be over until a real signal comes.
    pub fn interrupt_written(&mut self) {
        self.interrupt_sent = true;
        self.running.clear();
    }

    /// A call started. It does not start a turn: a start that comes after
    /// its turn's `Stop` (the tool hooks run in the background) must not
    /// open the turn again.
    pub fn tool_start(&mut self, id: &str, line: &str) {
        if self.finished.iter().any(|done| done == id) || self.running.iter().any(|r| r.id == id) {
            return;
        }
        if self.running.len() >= MAX_RUNNING {
            self.running.remove(0);
        }
        self.running.push(Running {
            id: id.to_owned(),
            line: line.to_owned(),
        });
    }

    pub fn tool_end(&mut self, id: &str) {
        self.running.retain(|running| running.id != id);
        // Ended twice (its hook and the pulse): kept once.
        if self.finished.iter().any(|done| done == id) {
            return;
        }
        if self.finished.len() >= MAX_FINISHED {
            self.finished.pop_front();
        }
        self.finished.push_back(id.to_owned());
    }

    /// An interrupt note in the transcript line that ends at byte `end`. A
    /// note read again after a stream rewind changes nothing. `true` when it
    /// ended the turn.
    pub fn interrupted_at(&mut self, end: u64) -> bool {
        if end <= self.noted_to {
            return false;
        }
        self.noted_to = end;
        self.stop();
        true
    }

    /// An interrupt note in the transcript line that starts at byte `start`
    /// and ends at or before `end_bound`, read by the frontend pulse
    /// (TASK-101, [`super::pulse`]). The same line taken by
    /// [`Self::interrupted_at`] first, or again here, changes nothing:
    /// `noted_to` then is past `start`. `true` when it ended the turn.
    pub fn interrupted_in(&mut self, start: u64, end_bound: u64) -> bool {
        if start < self.noted_to {
            return false;
        }
        self.noted_to = end_bound.max(self.noted_to);
        self.stop();
        true
    }

    /// The session works and no Esc was written into this turn yet: a turn
    /// or a tool call runs.
    pub fn busy(&self) -> bool {
        !self.interrupt_sent && self.working()
    }

    /// A turn or a call runs, stopped by Esc or not: a restart now cuts it
    /// off (TASK-047).
    pub fn working(&self) -> bool {
        self.turn || !self.running.is_empty()
    }

    /// Between a prompt and the end of its turn.
    pub fn in_turn(&self) -> bool {
        self.turn
    }

    pub fn interrupt_sent(&self) -> bool {
        self.interrupt_sent
    }

    /// `(id, line)` of the calls that run, oldest first.
    pub fn running(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.running
            .iter()
            .map(|running| (running.id.as_str(), running.line.as_str()))
    }
}

/// The first line of the status message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Ended,
    /// A permission prompt waits.
    Waiting,
    /// Esc was written; the end of the turn is not known yet.
    InterruptSent,
    /// The newest running call's line and how many more run.
    Tool {
        line: String,
        more: usize,
    },
    Thinking,
    Idle,
    /// The context is being compacted: `auto` (`None`: trigger unknown) and
    /// whole minutes since it began.
    Compacting {
        auto: Option<bool>,
        minutes: u64,
    },
}

/// What the session of a slot does: an ended session is ended, a waiting
/// prompt comes before a written Esc, that before running calls, a running
/// call before a bare turn.
pub fn phase(activity: Option<&Activity>, ended: bool, waiting: bool) -> Phase {
    if ended {
        return Phase::Ended;
    }
    if waiting {
        return Phase::Waiting;
    }
    let Some(activity) = activity else {
        return Phase::Idle;
    };
    if activity.interrupt_sent {
        return Phase::InterruptSent;
    }
    if let Some(newest) = activity.running.last() {
        return Phase::Tool {
            line: newest.line.clone(),
            more: activity.running.len() - 1,
        };
    }
    if activity.turn {
        Phase::Thinking
    } else {
        Phase::Idle
    }
}

/// Which buttons the message carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Buttons {
    /// ⏹: the session works, no prompt waits and its agent presses keys.
    pub interrupt: bool,
    /// ⏹ asks for its confirming press.
    pub confirm: bool,
    /// The session's client is outdated: a line and ⬆️ Обновить.
    pub update: bool,
    /// The share button of the owner's private view (TASK-064).
    pub share: Option<ShareButton>,
}

/// Which share button the status message carries (TASK-064).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareButton {
    /// 👥 В группу.
    Share,
    /// 🙈 Убрать из группы.
    Unshare,
    /// It asks for the confirming press.
    Confirm,
    /// 👥 Группы…: several groups to choose from (TASK-069).
    Pick,
}

/// The text and keyboard of the status message, without background tasks.
pub fn render(phase: &Phase, metrics: Option<&Metrics>, buttons: Buttons) -> (String, Value) {
    render_with_tasks(phase, metrics, buttons, &[])
}

/// The text and keyboard of the status message, with the session's active
/// background tasks below the usual lines. The keyboard is always
/// explicit: an empty one removes buttons an earlier edit showed.
pub fn render_with_tasks(
    phase: &Phase,
    metrics: Option<&Metrics>,
    buttons: Buttons,
    tasks: &[TaskView],
) -> (String, Value) {
    let head = match phase {
        Phase::Ended => "🏁 Сессия завершена".to_owned(),
        Phase::Waiting => "❓ Ждёт разрешения".to_owned(),
        Phase::InterruptSent => "⏹ Esc отправлен в терминал".to_owned(),
        Phase::Tool { line, more } => {
            let line = line.strip_prefix("• ").unwrap_or(line);
            let line = super::registry::cut(line, 200);
            match more {
                0 => format!("⚙️ {line}"),
                more => format!("⚙️ {line} (+{more})"),
            }
        }
        Phase::Thinking => "💭 Думает".to_owned(),
        Phase::Idle => "💤 Ждёт вас".to_owned(),
        Phase::Compacting { auto, minutes: 0 } => compacting_line(*auto),
        Phase::Compacting { auto, minutes } => format!("{} {minutes} мин", compacting_line(*auto)),
    };
    let numbers = metrics.map(Metrics::line).unwrap_or_default();
    let mut text = if numbers.is_empty() {
        head
    } else {
        format!("{head}\n{numbers}")
    };
    if buttons.update {
        text.push('\n');
        text.push_str(OUTDATED_LINE);
    }
    append_background(&mut text, tasks);
    let mut row = Vec::new();
    if buttons.interrupt {
        row.push(if buttons.confirm {
            json!({ "text": "⏹ Точно прервать?", "callback_data": CONFIRM })
        } else {
            json!({ "text": "⏹ Прервать", "callback_data": STOP })
        });
    }
    if buttons.update {
        row.push(json!({ "text": UPDATE_BUTTON, "callback_data": UPDATE }));
    }
    let mut rows = Vec::new();
    if !row.is_empty() {
        rows.push(row);
    }
    if let Some(share) = buttons.share {
        let (label, data) = match share {
            ShareButton::Share => (SHARE_BUTTON, SHARE),
            ShareButton::Unshare => (UNSHARE_BUTTON, UNSHARE),
            ShareButton::Confirm => (UNSHARE_CONFIRM_BUTTON, UNSHARE_CONFIRM),
            ShareButton::Pick => (GROUPS_BUTTON, GROUPS),
        };
        rows.push(vec![json!({ "text": label, "callback_data": data })]);
    }
    let keyboard = if rows.is_empty() {
        permissions::no_keyboard()
    } else {
        json!({ "inline_keyboard": rows })
    };
    (text, keyboard)
}

/// `3 мин 12 с`, `42 с`, `1 ч 5 мин`.
fn elapsed_words(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match (seconds / 3600, seconds % 3600 / 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds} с"),
        (0, minutes, seconds) => format!("{minutes} мин {seconds} с"),
        (hours, minutes, _) => format!("{hours} ч {minutes} мин"),
    }
}

const SECTIONS: [(BackgroundKind, &str, &str); 3] = [
    (BackgroundKind::Shell, "🖥 Shell", "Shell"),
    (BackgroundKind::Monitor, "👁 Monitor", "Monitor"),
    (BackgroundKind::Agent, "🤖 Agents", "Agent"),
];

/// Appends one section per non-empty kind while the whole text stays within
/// Telegram's limit; a section that does not fit shows as many tasks as fit
/// and a count. Shell always shows at most three rows.
fn append_background(text: &mut String, tasks: &[TaskView]) {
    if tasks.is_empty() {
        return;
    }
    let limit = transcript::TELEGRAM_TEXT_LIMIT;
    for (kind, header_name, fallback) in SECTIONS {
        let group: Vec<&TaskView> = tasks.iter().filter(|task| task.kind == kind).collect();
        if group.is_empty() {
            continue;
        }
        let header = format!("{header_name} · {}", group.len());
        let shell = kind == BackgroundKind::Shell;
        let lines: Vec<String> = group
            .iter()
            .take(if shell { 3 } else { group.len() })
            .map(|task| {
                let label = crate::background::clean_label(&task.label)
                    .unwrap_or_else(|| fallback.to_owned());
                let label = super::registry::cut(&label, MAX_TASK_LABEL);
                format!("{label} · {}", elapsed_words(task.elapsed))
            })
            .collect();
        let used = telegram_len(text) + telegram_len("\n\n");
        if used >= limit {
            break;
        }
        let section = section_text(&header, &lines, group.len(), shell, limit - used);
        if !section.is_empty() {
            text.push_str("\n\n");
            text.push_str(&section);
        }
    }
}

/// One section: its header and as many task lines as fit in `budget` UTF-16
/// units, reserving room for the exact number of hidden tasks.
fn section_text(
    header: &str,
    lines: &[String],
    total: usize,
    shell: bool,
    budget: usize,
) -> String {
    if telegram_len(header) >= budget {
        return String::new();
    }
    let mut out = header.to_owned();
    let overflow = |n| {
        if shell {
            format!("\n└ +{n}")
        } else {
            format!("\n└ … ещё {n}")
        }
    };
    let mut shown = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let remaining = total - index - 1;
        let branch = if remaining == 0 { "└ " } else { "├ " };
        let content = format!("{branch}{line}");
        let need = 1 + telegram_len(&content);
        let reserve = if remaining > 0 {
            telegram_len(&overflow(remaining))
        } else {
            0
        };
        if telegram_len(&out) + need + reserve <= budget {
            out.push('\n');
            out.push_str(&content);
            shown += 1;
        } else {
            break;
        }
    }
    if shown < total {
        let more = overflow(total - shown);
        if telegram_len(&out) + telegram_len(&more) <= budget {
            out.push_str(&more);
        } else {
            return String::new();
        }
    }
    out
}

/// The keyboard has a button with callback data `data`.
fn has_button(keyboard: &Value, data: &str) -> bool {
    keyboard["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .any(|button| button["callback_data"] == data)
}

/// The keyboard asks for the confirming ⏹ press.
pub fn asks_confirm(keyboard: &Value) -> bool {
    has_button(keyboard, CONFIRM)
}

/// The keyboard asks for the confirming unshare press (TASK-064).
pub fn asks_unshare_confirm(keyboard: &Value) -> bool {
    has_button(keyboard, UNSHARE_CONFIRM)
}

/// `keyboard` as a twin in the group shows it (TASK-064): without the share
/// button, empty rows dropped; an explicit empty keyboard when nothing is
/// left. Anything that is no inline keyboard stays as it is.
pub fn for_mirror(keyboard: &Value) -> Value {
    let Some(rows) = keyboard["inline_keyboard"].as_array() else {
        return keyboard.clone();
    };
    let share = |button: &Value| {
        [SHARE, UNSHARE, UNSHARE_CONFIRM, GROUPS]
            .iter()
            .any(|data| button["callback_data"] == *data)
    };
    let rows: Vec<Value> = rows
        .iter()
        .map(|row| match row.as_array() {
            Some(buttons) => Value::Array(
                buttons
                    .iter()
                    .filter(|button| !share(button))
                    .cloned()
                    .collect(),
            ),
            None => row.clone(),
        })
        .filter(|row| row.as_array().is_none_or(|buttons| !buttons.is_empty()))
        .collect();
    if rows.is_empty() {
        permissions::no_keyboard()
    } else {
        let mut mirrored = keyboard.clone();
        mirrored["inline_keyboard"] = Value::Array(rows);
        mirrored
    }
}

/// The words for how a compaction began.
fn trigger_words(auto: Option<bool>) -> &'static str {
    match auto {
        Some(true) => " (авто)",
        Some(false) => " (вручную)",
        None => "",
    }
}

/// The topic line (and the status head) of a compaction that began.
pub fn compacting_line(auto: Option<bool>) -> String {
    format!("🗜 Сжимаю контекст{}…", trigger_words(auto))
}

/// The topic line of a compaction that ended after `took`; `before` and
/// `after`: the context percentages, shown when both are known.
pub fn compacted_line(took: Duration, before: Option<u32>, after: Option<u32>) -> String {
    let seconds = took.as_secs();
    let took = match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds} с"),
        (minutes, 0) => format!("{minutes} мин"),
        (minutes, seconds) => format!("{minutes} мин {seconds} с"),
    };
    match before.zip(after) {
        Some((before, after)) => format!("🗜 Контекст сжат за {took}: {before}% → {after}%"),
        None => format!("🗜 Контекст сжат за {took}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_ends_twice_is_kept_once() {
        let mut activity = Activity::default();
        activity.tool_end("keep");
        for _ in 0..2 * MAX_FINISHED {
            activity.tool_end("again");
        }
        activity.tool_start("keep", "Bash: x");
        assert_eq!(activity.running().count(), 0, "still known as finished");
    }

    fn metrics() -> Metrics {
        Metrics {
            model: Some("Opus 5.5".into()),
            effort: Some("high".into()),
            context: Some(50),
            five_hour: Some(3),
            seven_day: None,
            seven_day_window: None,
            limits_stale: None,
        }
    }

    #[test]
    fn a_kimi_month_reads_mo_and_stale_numbers_say_so() {
        let kimi = Metrics {
            model: Some("kimi-for-coding".into()),
            effort: None,
            context: None,
            five_hour: Some(82),
            seven_day: Some(15),
            seven_day_window: Some(SecondWindow::Month),
            limits_stale: Some(true),
        };
        assert_eq!(
            kimi.line(),
            "kimi-for-coding · 5h 82% · mo 15% · лимиты устарели"
        );
        // Fresh numbers: no suffix, the `mo` label stays.
        let fresh = Metrics {
            limits_stale: None,
            ..kimi.clone()
        };
        assert_eq!(fresh.line(), "kimi-for-coding · 5h 82% · mo 15%");
        // A stale mark without any window shows nothing.
        let empty = Metrics {
            five_hour: None,
            seven_day: None,
            ..kimi.clone()
        };
        assert_eq!(empty.line(), "kimi-for-coding");
        // The native window keeps its `7d` label.
        let anthropic = Metrics {
            seven_day_window: None,
            ..kimi
        };
        assert_eq!(
            anthropic.line(),
            "kimi-for-coding · 5h 82% · 7d 15% · лимиты устарели"
        );
    }

    fn buttons(keyboard: &Value) -> Vec<(String, String)> {
        keyboard["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap().iter())
            .map(|button| {
                (
                    button["text"].as_str().unwrap().to_owned(),
                    button["callback_data"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn the_first_line_follows_what_the_session_does() {
        let mut activity = Activity::default();
        assert_eq!(phase(Some(&activity), false, false), Phase::Idle);
        activity.prompt();
        assert_eq!(phase(Some(&activity), false, false), Phase::Thinking);
        activity.tool_start("t1", "• Bash: Run tests");
        activity.tool_start("t2", "• Read: a.rs");
        assert_eq!(
            phase(Some(&activity), false, false),
            Phase::Tool {
                line: "• Read: a.rs".into(),
                more: 1
            }
        );
        activity.tool_end("t1");
        assert_eq!(phase(Some(&activity), false, true), Phase::Waiting);
        assert_eq!(phase(Some(&activity), true, true), Phase::Ended);
        activity.tool_end("t2");
        assert_eq!(phase(Some(&activity), false, false), Phase::Thinking);
        activity.stop();
        assert_eq!(phase(Some(&activity), false, false), Phase::Idle);
        assert!(!activity.busy());
        assert_eq!(phase(None, false, false), Phase::Idle);
    }

    #[test]
    fn a_written_esc_is_not_the_end_of_the_turn() {
        let mut activity = Activity::default();
        activity.prompt();
        activity.tool_start("t1", "• Bash: sleep");
        activity.interrupt_written();
        assert_eq!(phase(Some(&activity), false, false), Phase::InterruptSent);
        assert!(!activity.busy(), "no second Esc for the same turn");
        // A prompt that opened meanwhile still comes first.
        assert_eq!(phase(Some(&activity), false, true), Phase::Waiting);
        // A late start of a call from before Esc does not bring ⏹ back.
        activity.tool_start("t2", "• Read: a.rs");
        assert_eq!(phase(Some(&activity), false, false), Phase::InterruptSent);
        activity.stop();
        assert_eq!(phase(Some(&activity), false, false), Phase::Idle);
        activity.interrupt_written();
        activity.prompt();
        assert_eq!(phase(Some(&activity), false, false), Phase::Thinking);
        assert!(activity.busy());
        activity.interrupt_written();
        assert!(activity.interrupted_at(10));
        assert_eq!(phase(Some(&activity), false, false), Phase::Idle);
    }

    #[test]
    fn a_start_after_its_end_and_a_repeated_start_change_nothing() {
        let mut activity = Activity::default();
        activity.tool_end("t1");
        activity.tool_start("t1", "• Read: a.rs");
        assert!(!activity.busy(), "the end came first: nothing runs");
        activity.tool_start("t2", "• Bash: x");
        activity.tool_start("t2", "• Bash: x");
        assert_eq!(activity.running.len(), 1);
        for index in 0..MAX_RUNNING + 3 {
            activity.tool_start(&format!("n{index}"), "• Read");
        }
        assert_eq!(activity.running.len(), MAX_RUNNING);
        for index in 0..MAX_FINISHED + 3 {
            activity.tool_end(&format!("e{index}"));
        }
        assert_eq!(activity.finished.len(), MAX_FINISHED);
    }

    #[test]
    fn a_start_after_stop_does_not_open_the_turn_again() {
        let mut activity = Activity::default();
        activity.prompt();
        activity.stop();
        activity.tool_start("t1", "• Read: a.rs");
        activity.tool_end("t1");
        assert_eq!(phase(Some(&activity), false, false), Phase::Idle);
        assert!(!activity.busy());
    }

    #[test]
    fn an_interrupt_note_ends_the_turn_once() {
        let mut activity = Activity::default();
        activity.prompt();
        activity.tool_start("t1", "• Bash: sleep");
        assert!(activity.interrupted_at(100));
        assert!(!activity.busy());
        activity.prompt();
        // The same note read again after a rewind: the new turn stays.
        assert!(!activity.interrupted_at(100));
        assert!(activity.busy());
        assert!(activity.interrupted_at(250));
        assert!(!activity.busy());
    }

    #[test]
    fn the_message_shows_the_phase_the_numbers_and_the_buttons() {
        let (text, keyboard) = render(&Phase::Idle, Some(&metrics()), Buttons::default());
        assert_eq!(text, "💤 Ждёт вас\nOpus 5.5 · high · ctx 50% · 5h 3%");
        assert_eq!(keyboard, permissions::no_keyboard());
        let (text, _) = render(&Phase::Thinking, None, Buttons::default());
        assert_eq!(text, "💭 Думает");
        let (text, _) = render(&Phase::Ended, Some(&Metrics::default()), Buttons::default());
        assert_eq!(text, "🏁 Сессия завершена");
        let (text, _) = render(&Phase::InterruptSent, None, Buttons::default());
        assert_eq!(text, "⏹ Esc отправлен в терминал");
        let running = Phase::Tool {
            line: "• Bash: Run tests".into(),
            more: 2,
        };
        let stop = Buttons {
            interrupt: true,
            confirm: false,
            update: false,
            share: None,
        };
        let (text, keyboard) = render(&running, None, stop);
        assert_eq!(text, "⚙️ Bash: Run tests (+2)");
        assert_eq!(
            buttons(&keyboard),
            [("⏹ Прервать".to_owned(), STOP.to_owned())]
        );
        let confirm = Buttons {
            confirm: true,
            ..stop
        };
        let outdated = Buttons {
            update: true,
            ..stop
        };
        let (text, keyboard) = render(&Phase::Idle, Some(&metrics()), outdated);
        assert_eq!(
            text,
            "💤 Ждёт вас\nOpus 5.5 · high · ctx 50% · 5h 3%\n⬆️ Клиент cctg устарел"
        );
        assert_eq!(
            buttons(&keyboard),
            [
                ("⏹ Прервать".to_owned(), STOP.to_owned()),
                (UPDATE_BUTTON.to_owned(), UPDATE.to_owned())
            ]
        );
        let (_, keyboard) = render(&running, None, confirm);
        assert_eq!(
            buttons(&keyboard),
            [("⏹ Точно прервать?".to_owned(), CONFIRM.to_owned())]
        );
    }

    #[test]
    fn metrics_survive_the_registry_file_and_leave_out_what_is_unknown() {
        let json = serde_json::to_value(metrics()).unwrap();
        assert_eq!(
            json,
            json!({ "model": "Opus 5.5", "effort": "high", "context": 50, "five_hour": 3 })
        );
        assert_eq!(serde_json::from_value::<Metrics>(json).unwrap(), metrics());
        assert_eq!(
            serde_json::from_value::<Metrics>(json!({})).unwrap(),
            Metrics::default()
        );
    }

    #[test]
    fn only_status_buttons_parse_and_they_fit_callback_data() {
        assert_eq!(parse_callback(STOP), Some(Press::Stop));
        assert_eq!(parse_callback(CONFIRM), Some(Press::Confirm));
        assert_eq!(parse_callback(UPDATE), Some(Press::Update));
        assert_eq!(parse_callback(SHARE), Some(Press::Share));
        assert_eq!(parse_callback(UNSHARE), Some(Press::Unshare));
        assert_eq!(parse_callback(UNSHARE_CONFIRM), Some(Press::UnshareConfirm));
        assert_eq!(parse_callback(GROUPS), Some(Press::Groups));
        for other in [
            "allow:abcde",
            "resume:x",
            "status:",
            "status:stop ",
            "",
            "update:x",
        ] {
            assert_eq!(parse_callback(other), None, "{other}");
        }
        // Telegram allows 1-64 bytes of callback data.
        for data in [
            STOP,
            CONFIRM,
            UPDATE,
            SHARE,
            UNSHARE,
            UNSHARE_CONFIRM,
            GROUPS,
        ] {
            assert!(data.len() <= 64);
        }
        let session = "5e551017-0000-4000-8000-000000000001";
        let keyboard = update_keyboard(session).unwrap();
        let data = keyboard["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        assert_eq!(parse_update(data), Some(session));
        assert_eq!(parse_update("update:"), None);
        assert_eq!(parse_update("status:update"), None);
        assert_eq!(
            update_keyboard(&"x".repeat(58)),
            None,
            "65 bytes do not fit"
        );
        assert!(outdated_text(Some("ab12cd34"), "ffee0011").contains("ab12cd34"));
        assert!(outdated_text(None, "ffee0011").contains("ffee0011"));
    }

    /// TASK-064: the share button is a row of its own, and a twin in the
    /// group shows the keyboard without it.
    #[test]
    fn the_share_button_is_its_own_row_and_the_mirror_drops_it() {
        let rows = |keyboard: &Value| -> Vec<Vec<String>> {
            keyboard["inline_keyboard"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    row.as_array()
                        .unwrap()
                        .iter()
                        .map(|button| button["callback_data"].as_str().unwrap().to_owned())
                        .collect()
                })
                .collect()
        };
        for (share, label, data) in [
            (ShareButton::Share, SHARE_BUTTON, SHARE),
            (ShareButton::Unshare, UNSHARE_BUTTON, UNSHARE),
            (
                ShareButton::Confirm,
                UNSHARE_CONFIRM_BUTTON,
                UNSHARE_CONFIRM,
            ),
            (ShareButton::Pick, GROUPS_BUTTON, GROUPS),
        ] {
            let all = Buttons {
                interrupt: true,
                confirm: false,
                update: true,
                share: Some(share),
            };
            let (_, keyboard) = render(&Phase::Thinking, None, all);
            assert_eq!(
                rows(&keyboard),
                [
                    vec![STOP.to_owned(), UPDATE.to_owned()],
                    vec![data.to_owned()]
                ]
            );
            assert_eq!(buttons(&keyboard)[2].0, label);
            assert_eq!(
                asks_unshare_confirm(&keyboard),
                share == ShareButton::Confirm
            );
            let mirrored = for_mirror(&keyboard);
            assert_eq!(rows(&mirrored), [vec![STOP.to_owned(), UPDATE.to_owned()]]);
            // A keyboard with the share button alone: the twin has none.
            let alone = Buttons {
                share: Some(share),
                ..Buttons::default()
            };
            let (_, keyboard) = render(&Phase::Idle, None, alone);
            assert_eq!(rows(&keyboard), [vec![data.to_owned()]]);
            assert_eq!(for_mirror(&keyboard), permissions::no_keyboard());
        }
        assert_eq!(
            for_mirror(&permissions::no_keyboard()),
            permissions::no_keyboard()
        );
        assert_eq!(for_mirror(&Value::Null), Value::Null);
    }

    #[test]
    fn a_compaction_reads_as_its_trigger_time_and_numbers() {
        let compacting = |auto, minutes| {
            render(
                &Phase::Compacting { auto, minutes },
                None,
                Buttons::default(),
            )
            .0
        };
        assert_eq!(compacting(Some(true), 0), "🗜 Сжимаю контекст (авто)…");
        assert_eq!(
            compacting(Some(false), 2),
            "🗜 Сжимаю контекст (вручную)… 2 мин"
        );
        assert_eq!(compacting(None, 0), "🗜 Сжимаю контекст…");
        let (text, _) = render(
            &Phase::Compacting {
                auto: Some(true),
                minutes: 1,
            },
            Some(&metrics()),
            Buttons::default(),
        );
        assert_eq!(
            text,
            "🗜 Сжимаю контекст (авто)… 1 мин\nOpus 5.5 · high · ctx 50% · 5h 3%"
        );
        assert_eq!(compacting_line(Some(false)), "🗜 Сжимаю контекст (вручную)…");
        let secs = Duration::from_secs;
        assert_eq!(
            compacted_line(secs(42), Some(81), Some(12)),
            "🗜 Контекст сжат за 42 с: 81% → 12%"
        );
        assert_eq!(
            compacted_line(secs(125), Some(81), None),
            "🗜 Контекст сжат за 2 мин 5 с"
        );
        assert_eq!(
            compacted_line(secs(120), None, Some(12)),
            "🗜 Контекст сжат за 2 мин"
        );
        assert_eq!(
            compacted_line(Duration::from_millis(300), None, None),
            "🗜 Контекст сжат за 0 с"
        );
    }

    #[test]
    fn a_long_call_line_is_cut() {
        let long = format!("• Bash: {}", "я".repeat(5000));
        let (text, _) = render(
            &Phase::Tool {
                line: long,
                more: 0,
            },
            None,
            Buttons::default(),
        );
        assert!(transcript::telegram_len(&text) < 300, "{}", text.len());
    }

    fn task(kind: BackgroundKind, label: &str, seconds: u64) -> TaskView {
        TaskView {
            kind,
            label: label.to_owned(),
            elapsed: Duration::from_secs(seconds),
        }
    }

    #[test]
    fn background_tasks_are_sections_with_counts_branches_and_elapsed() {
        let tasks = [
            task(BackgroundKind::Shell, "cargo test --workspace", 192),
            task(BackgroundKind::Shell, "npm run dev", 724),
            task(BackgroundKind::Monitor, "Watching CI pipeline", 261),
            task(
                BackgroundKind::Agent,
                "Explore: исследование архитектуры",
                63,
            ),
            task(BackgroundKind::Agent, "Review: проверка изменений", 42),
        ];
        let (text, _) = render_with_tasks(
            &Phase::Thinking,
            Some(&metrics()),
            Buttons::default(),
            &tasks,
        );
        assert_eq!(
            text,
            "💭 Думает\nOpus 5.5 · high · ctx 50% · 5h 3%\n\n🖥 Shell · 2\n├ cargo test --workspace · 3 мин 12 с\n└ npm run dev · 12 мин 4 с\n\n👁 Monitor · 1\n└ Watching CI pipeline · 4 мин 21 с\n\n🤖 Agents · 2\n├ Explore: исследование архитектуры · 1 мин 3 с\n└ Review: проверка изменений · 42 с"
        );
    }

    #[test]
    fn only_shells_fold_and_their_count_does_not_hide_other_sections() {
        let mut tasks: Vec<_> = (0..5)
            .map(|n| task(BackgroundKind::Shell, &format!("job-{n}"), n))
            .collect();
        tasks.extend((0..4).map(|_| task(BackgroundKind::Monitor, "watch", 0)));
        tasks.push(task(BackgroundKind::Agent, "review", 0));
        let (text, _) = render_with_tasks(&Phase::Thinking, None, Buttons::default(), &tasks);
        assert!(text.contains("Shell · 5"), "{text}");
        assert_eq!(text.matches("job-").count(), 3);
        assert!(text.contains("└ +2\n\n"), "{text}");
        assert_eq!(text.matches("watch ·").count(), 4);
        assert!(text.contains("review ·"));
        tasks.drain(0..2);
        let (text, _) = render_with_tasks(&Phase::Thinking, None, Buttons::default(), &tasks);
        assert!(text.contains("Shell · 3"));
        assert!(!text.contains("└ +"));
        assert!(text.contains("└ job-4 ·"));
    }

    #[test]
    fn without_tasks_the_status_is_exactly_as_before() {
        let cases = [
            (Phase::Idle, Some(metrics()), Buttons::default()),
            (Phase::Thinking, None, Buttons::default()),
            (Phase::Ended, Some(Metrics::default()), Buttons::default()),
            (
                Phase::Tool {
                    line: "• Bash: sleep".into(),
                    more: 1,
                },
                Some(metrics()),
                Buttons {
                    interrupt: true,
                    confirm: false,
                    update: true,
                    share: None,
                },
            ),
        ];
        for (phase, metrics, buttons) in cases {
            let before = render(&phase, metrics.as_ref(), buttons);
            let after = render_with_tasks(&phase, metrics.as_ref(), buttons, &[]);
            assert_eq!(after, before);
        }
    }

    #[test]
    fn empty_sections_are_hidden_and_a_single_task_has_no_top_branch() {
        let tasks = [task(BackgroundKind::Monitor, "logs", 5)];
        let (text, _) = render_with_tasks(&Phase::Idle, None, Buttons::default(), &tasks);
        assert_eq!(text, "💤 Ждёт вас\n\n👁 Monitor · 1\n└ logs · 5 с");
        assert!(!text.contains("Shell"));
        assert!(!text.contains("Agents"));
    }

    #[test]
    fn long_labels_are_cut_cleanly() {
        let long = "я".repeat(300);
        let tasks = [task(BackgroundKind::Shell, &long, 1)];
        let (text, _) = render_with_tasks(&Phase::Idle, None, Buttons::default(), &tasks);
        let line = text.lines().last().unwrap();
        let label = line
            .trim_start_matches("└ ")
            .rsplit_once(" · ")
            .map(|(label, _)| label)
            .unwrap();
        assert!(label.ends_with('…'), "{label}");
        assert!(
            telegram_len(label) <= MAX_TASK_LABEL,
            "{}",
            telegram_len(label)
        );
        assert!(
            telegram_len(line) < MAX_TASK_LABEL + 20,
            "{}",
            telegram_len(line)
        );
        // A label with control characters is folded to one clean line.
        let dirty = [task(BackgroundKind::Shell, "a\nb\tc\u{1}", 0)];
        let (text, _) = render_with_tasks(&Phase::Idle, None, Buttons::default(), &dirty);
        assert_eq!(text, "💤 Ждёт вас\n\n🖥 Shell · 1\n└ a b c · 0 с");
    }

    #[test]
    fn overflow_keeps_the_message_within_the_telegram_limit_and_says_how_many_are_left() {
        let tasks: Vec<TaskView> = (0..60)
            .map(|index| {
                task(
                    BackgroundKind::Shell,
                    &format!(
                        "task number {index} with a fairly long descriptive name {}",
                        "x".repeat(50)
                    ),
                    3600 + index,
                )
            })
            .collect();
        let (text, _) =
            render_with_tasks(&Phase::Idle, Some(&metrics()), Buttons::default(), &tasks);
        assert!(
            telegram_len(&text) <= transcript::TELEGRAM_TEXT_LIMIT,
            "{} units",
            telegram_len(&text)
        );
        assert!(text.ends_with("└ +57"), "{text}");
        assert_eq!(text.matches("task number ").count(), 3);
        assert!(text.contains("🖥 Shell · 60"), "{text}");
        // Every finished section ends with the bottom branch.
        let lines: Vec<&str> = text.lines().collect();
        let more = lines
            .iter()
            .position(|line| line.starts_with("└ +"))
            .unwrap();
        assert!(lines[more - 1].starts_with("├ "), "{text}");
    }
}
