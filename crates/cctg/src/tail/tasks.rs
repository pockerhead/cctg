//! Shell lifetimes in the main Claude Code transcript. A notification can
//! precede its launch result, and a task id can be reused. Correlate both
//! ids, retaining neither tool arguments nor notification text.

use std::collections::VecDeque;
use std::io::{Seek, SeekFrom};
use std::time::SystemTime;

use serde_json::Value;

use super::{Caps, MAX_ID, OwnProject, at_line_start, open_transcript, read_lines};
use crate::background::{MAX_SHELLS, is_task_id};

const RECENT: usize = 256;

#[derive(Debug, PartialEq, Eq)]
struct Shell {
    task: String,
    call: String,
}

impl Shell {
    fn ids(&self) -> (&str, &str) {
        (&self.task, &self.call)
    }
}

#[derive(Debug)]
struct Call {
    id: String,
    source: Option<String>,
    stop: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Observer {
    session: String,
    offset: u64,
    last_read: Option<(u64, SystemTime)>,
    calls: VecDeque<Call>,
    live: VecDeque<Shell>,
    finished: VecDeque<Shell>,
    early: VecDeque<Shell>,
}

impl Observer {
    /// One bounded read. A partial line stays at the cursor. A missing file
    /// can be moving between worktrees, so keep the old cursor until it opens.
    pub fn scan(&mut self, project: &OwnProject, session: &str) -> bool {
        if self.session != session {
            *self = Self::default();
        }
        let Some(mut file) = open_transcript(project, session) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        let version = meta.modified().ok().map(|time| (meta.len(), time));
        if self.last_read.is_some() && self.last_read == version {
            // Also avoid rereading an unchanged, possibly long partial line.
            return false;
        }
        // A rewrite of the same length can leave a newline at the cursor.
        if self.last_read.is_some_and(|(len, _)| len == meta.len())
            || self.offset > meta.len()
            || !at_line_start(&mut file, self.offset)
        {
            *self = Self::default();
        }
        self.last_read = None;
        if self.session.is_empty() {
            self.session = session.to_owned();
        }
        if self.offset == meta.len() || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        // One unit per relevant row always fits, so read_lines never defers
        // a row after we have applied it. Its byte cap covers skipped rows.
        let (_, to, more) = read_lines(
            file,
            self.offset,
            meta.len(),
            Caps {
                weight: super::MAX_CHUNK_LINES,
            },
            |line, _| self.observe(line).into_iter().collect(),
            |()| 1,
        );
        self.offset = to;
        if !more {
            self.last_read = version;
        }
        more
    }

    pub fn live(&self) -> impl Iterator<Item = (&str, &str)> {
        self.live.iter().map(Shell::ids)
    }

    pub fn finished(&self) -> impl Iterator<Item = (&str, &str)> {
        self.finished.iter().map(Shell::ids)
    }

    fn observe(&mut self, line: &str) -> Option<()> {
        if line.len() > super::MAX_CHUNK_BYTES as usize
            || !(line.contains("tool_use") || line.contains("task-notification"))
        {
            return None;
        }
        let row: Value = serde_json::from_str(line).ok()?;
        if row["sessionId"] != self.session
            || row["isSidechain"] == true
            || !row["agentId"].is_null()
        {
            return None;
        }
        let content = &row["message"]["content"];
        match row["type"].as_str()? {
            "assistant" if row["message"]["role"] == "assistant" => {
                for block in content.as_array()? {
                    if let Some(call) = Call::parse(block, &row["uuid"]) {
                        push(&mut self.calls, call, MAX_SHELLS);
                    }
                }
            }
            "user" if row["message"]["role"] == "user" && content.is_array() => {
                self.result(&row)?;
            }
            // While busy, a notice is attached to the turn. When idle, it
            // opens a new one. A resumed session can also get a harness
            // notice without an origin. Neither the queue nor raw prompt
            // text identifies the producer.
            "attachment" | "user" => {
                let shell = notification(&row)?;
                if let Some(index) = self.live.iter().position(|seen| seen == &shell) {
                    self.live.remove(index);
                    push(&mut self.finished, shell, RECENT);
                } else if !self.finished.contains(&shell) && !self.early.contains(&shell) {
                    push(&mut self.early, shell, RECENT);
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn result(&mut self, row: &Value) -> Option<()> {
        let [block] = row["message"]["content"].as_array()?.as_slice() else {
            return None;
        };
        if block["type"] != "tool_result" {
            return None;
        }
        let id = block["tool_use_id"].as_str()?;
        let source = row["sourceToolAssistantUUID"].as_str();
        let index = self
            .calls
            .iter()
            .position(|call| call.id == id && source == call.source.as_deref())?;
        let call = self.calls.remove(index)?;
        let result = &row["toolUseResult"];
        if block["is_error"] == true || result["interrupted"] == true {
            return None;
        }
        if call.stop {
            let task = result
                .get("task_id")
                .or_else(|| result.get("shell_id"))?
                .as_str()?;
            let index = self.live.iter().position(|shell| shell.task == task)?;
            push(&mut self.finished, self.live.remove(index)?, RECENT);
            return Some(());
        }
        let task = result["backgroundTaskId"]
            .as_str()
            .filter(|id| is_task_id(id))?;
        let shell = Shell {
            task: task.to_owned(),
            call: call.id,
        };
        if self.finished.contains(&shell) || self.live.contains(&shell) {
            return None;
        }
        if let Some(index) = self.early.iter().position(|seen| seen == &shell) {
            self.early.remove(index);
            push(&mut self.finished, shell, RECENT);
        } else {
            self.live.retain(|seen| seen.task != shell.task);
            push(&mut self.live, shell, MAX_SHELLS);
        }
        Some(())
    }
}

impl Call {
    fn parse(block: &Value, source: &Value) -> Option<Self> {
        if block["type"] != "tool_use" {
            return None;
        }
        let stop = match block["name"].as_str()? {
            "Bash" | "PowerShell" => false,
            "TaskStop" | "KillShell" | "KillBash" => true,
            _ => return None,
        };
        let id = block["id"].as_str().filter(|id| valid_call(id))?;
        Some(Self {
            id: id.to_owned(),
            source: source
                .as_str()
                .filter(|s| s.len() <= MAX_ID)
                .map(str::to_owned),
            stop,
        })
    }
}

fn push<T>(queue: &mut VecDeque<T>, value: T, limit: usize) {
    if queue.len() == limit {
        queue.pop_front();
    }
    queue.push_back(value);
}

fn valid_call(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn notification(row: &Value) -> Option<Shell> {
    let task_origin = |record: &Value| {
        record["origin"]["kind"] == "task-notification"
            && record["origin"]["producer"] == "session-task"
    };
    let text = if row["type"] == "attachment" {
        let a = &row["attachment"];
        let resumed = a["origin"].is_null() && a["rowSource"] == "harness";
        if a["type"] != "queued_command"
            || a["commandMode"] != "task-notification"
            || !(task_origin(a) || resumed)
        {
            return None;
        }
        a["prompt"].as_str()?
    } else if row["message"]["role"] == "user" && task_origin(row) {
        row["message"]["content"].as_str()?
    } else {
        return None;
    };
    // Read the envelope in order. Never search inside summary, output or
    // Monitor event text for a task id or a terminal status.
    let mut lines = text.lines();
    if lines.next()? != "<task-notification>" || lines.next_back()? != "</task-notification>" {
        return None;
    }
    let task = lines
        .next()?
        .strip_prefix("<task-id>")?
        .strip_suffix("</task-id>")?;
    let call = lines
        .next()?
        .strip_prefix("<tool-use-id>")?
        .strip_suffix("</tool-use-id>")?;
    let mut status = lines.next()?;
    if status.starts_with("<task-type>") && status.ends_with("</task-type>") {
        status = lines.next()?;
    }
    if status.starts_with("<output-file>") && status.ends_with("</output-file>") {
        status = lines.next()?;
    }
    if !is_task_id(task)
        || !valid_call(call)
        || !matches!(
            status,
            "<status>completed</status>"
                | "<status>failed</status>"
                | "<status>killed</status>"
                | "<status>stopped</status>"
        )
    {
        return None;
    }
    Some(Shell {
        task: task.to_owned(),
        call: call.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::io::Write;

    fn call(name: &str, id: &str) -> Value {
        json!({"sessionId":"s","type":"assistant","uuid":id,
            "message":{"role":"assistant","content":[{"type":"tool_use","id":id,"name":name}]}})
    }

    fn result(call: &str, data: Value) -> Value {
        json!({"sessionId":"s","type":"user","sourceToolAssistantUUID":call,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":call}]},
            "toolUseResult":data})
    }

    fn start(name: &str, id: &str, task: &str) -> String {
        let data = json!({"backgroundTaskId":task,"interrupted":false});
        format!("{}\n{}\n", call(name, id), result(id, data))
    }

    fn notice(task: &str, call: &str, status: &str) -> Value {
        let prompt = format!(
            "<task-notification>\n<task-id>{task}</task-id>\n<tool-use-id>{call}</tool-use-id>\n\
             <output-file>/tmp/tasks/{task}.output</output-file>\n<status>{status}</status>\n\
             <summary>done</summary>\n</task-notification>"
        );
        json!({"sessionId":"s","type":"attachment","attachment":{"type":"queued_command",
            "commandMode":"task-notification","prompt":prompt,
            "origin":{"kind":"task-notification","producer":"session-task"}}})
    }

    fn read(text: &str) -> Observer {
        let mut tasks = Observer {
            session: "s".into(),
            ..Observer::default()
        };
        for line in text.lines() {
            tasks.observe(line);
        }
        tasks
    }

    #[test]
    fn notices_during_a_turn_after_stop_and_on_resume() {
        let mut tasks = read(
            &(start("Bash", "a", "b1")
                + &start("PowerShell", "b", "b2")
                + &start("Bash", "c", "b3")
                + &start("Bash", "d", "b4")),
        );
        assert_eq!(tasks.live().count(), 4);
        tasks.observe(&notice("b1", "a", "completed").to_string());
        tasks.observe(&notice("b2", "b", "failed").to_string());
        let idle = notice("b3", "c", "killed");
        let user = json!({"sessionId":"s","type":"user","origin":idle["attachment"]["origin"],
            "message":{"role":"user","content":idle["attachment"]["prompt"]}});
        tasks.observe(&user.to_string());
        assert_eq!(tasks.live().collect::<Vec<_>>(), [("b4", "d")]);
        let resumed = json!({"sessionId":"s","type":"attachment","attachment":{
            "type":"queued_command","commandMode":"task-notification","rowSource":"harness",
            "prompt":"<task-notification>\n<task-id>b4</task-id>\n<tool-use-id>d</tool-use-id>\n<status>stopped</status>\n<summary>old</summary>\n<note>resume</note>\n</task-notification>"}});
        tasks.observe(&resumed.to_string());
        assert_eq!(tasks.live().count(), 0);
        assert_eq!(
            tasks.finished().collect::<Vec<_>>(),
            [("b1", "a"), ("b2", "b"), ("b3", "c"), ("b4", "d")]
        );
    }

    #[test]
    fn spoofed_or_nonterminal_notices_and_wrong_calls_are_ignored() {
        let mut tasks = read(&start("Bash", "a", "b1"));
        let mut spoof = notice("b1", "a", "completed");
        spoof["attachment"]["origin"]["kind"] = json!("human");
        let text = spoof["attachment"]["prompt"].clone();
        let mut foreign = notice("b1", "a", "completed");
        foreign["sessionId"] = json!("another");
        let mut child = notice("b1", "a", "completed");
        child["isSidechain"] = json!(true);
        for row in [
            spoof,
            foreign,
            child,
            json!({"type":"queue-operation","operation":"enqueue","sessionId":"s","content":text}),
            json!({"sessionId":"s","type":"user","message":{"role":"user","content":text}}),
            notice("b1", "wrong", "failed"),
            notice("b1", "a", "running"),
            notice("b1", "a", "running</status>\n<status>completed"),
        ] {
            tasks.observe(&row.to_string());
        }
        assert_eq!(tasks.live().collect::<Vec<_>>(), [("b1", "a")]);
        assert_eq!(tasks.finished().count(), 0);
    }

    #[test]
    fn only_a_successful_shell_result_of_its_own_call_can_open_a_task() {
        let mut tasks = Observer {
            session: "s".into(),
            ..Observer::default()
        };
        let data = json!({"backgroundTaskId":"b"});
        let mut failed = result("f", data.clone());
        failed["message"]["content"][0]["is_error"] = json!(true);
        let mut wrong = result("r", data.clone());
        wrong["sourceToolAssistantUUID"] = json!("wrong");
        let mut missing = result("no-source", data.clone());
        missing["sourceToolAssistantUUID"] = Value::Null;
        for row in [
            result("orphan", data.clone()),
            call("Bash", "f"),
            failed,
            call("Bash", "r"),
            wrong,
            call("Bash", "no-source"),
            missing,
            call("Bash", "i"),
            result("i", json!({"backgroundTaskId":"b","interrupted":true})),
            call("PowerShell", "p"),
            result("p", json!({"stdout":"foreground"})),
            call("Bash", "x"),
            result("x", json!({"backgroundTaskId":"../bad"})),
            call("Monitor", "m"),
            result("m", json!({"taskId":"b"})),
            notice("b", "m", "completed"),
            call("Agent", "a"),
            result("a", data),
            notice("b", "a", "completed"),
        ] {
            tasks.observe(&row.to_string());
        }
        assert_eq!(tasks.live().count(), 0);
        assert_eq!(tasks.finished().count(), 0);
    }

    #[test]
    fn repeated_launches_early_notice_and_explicit_stop_match_the_right_call() {
        let early = notice("b", "first", "completed");
        let one = start("Bash", "first", "b");
        let two = start("PowerShell", "next", "b");
        let mut tasks = read(&format!("{early}\n{one}{one}{two}{early}\n"));
        assert_eq!(tasks.live().collect::<Vec<_>>(), [("b", "next")]);
        assert_eq!(tasks.finished().collect::<Vec<_>>(), [("b", "first")]);
        tasks.observe(&call("TaskStop", "stop").to_string());
        tasks.observe(&result("stop", json!({"task_id":"b","task_type":"local_bash"})).to_string());
        assert_eq!(tasks.live().count(), 0);
        assert_eq!(
            tasks.finished().collect::<Vec<_>>(),
            [("b", "first"), ("b", "next")]
        );
    }

    #[test]
    fn scan_resumes_at_whole_rows_and_resets_on_truncation_or_new_session() {
        let folder = tempfile::tempdir().unwrap();
        let project = OwnProject::at(folder.path().to_owned());
        let path = folder.path().join("s.jsonl");
        let mut tasks = Observer::default();
        let rows = start("Bash", "a", "b");
        let partial = format!("{rows}{}", notice("b", "a", "completed"));
        fs::write(&path, partial).unwrap();
        assert!(!tasks.scan(&project, "s"));
        assert_eq!(tasks.offset, rows.len() as u64);
        assert_eq!(tasks.live().count(), 1);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(!tasks.scan(&project, "s"));
        assert_eq!(tasks.live().count(), 0);
        assert_eq!(tasks.finished().count(), 1);
        fs::write(&path, start("Bash", "c", "d")).unwrap();
        assert!(!tasks.scan(&project, "s"));
        assert_eq!(tasks.live().collect::<Vec<_>>(), [("d", "c")]);
        assert_eq!(tasks.finished().count(), 0);
        fs::write(&path, start("Bash", "e", "f")).unwrap();
        // Force a distinct modification time even on a coarse filesystem.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
            .unwrap();
        assert!(!tasks.scan(&project, "s"));
        assert_eq!(tasks.live().collect::<Vec<_>>(), [("f", "e")]);
        assert!(!tasks.scan(&project, "other"));
        assert_eq!(tasks.live().count(), 0);
    }

    #[test]
    fn a_restart_replays_in_bounded_pages_and_keeps_only_recent_pairs() {
        let folder = tempfile::tempdir().unwrap();
        let project = OwnProject::at(folder.path().to_owned());
        let mut rows = String::new();
        for i in 0..RECENT + MAX_SHELLS + 2 {
            let id = format!("t{i}");
            rows.push_str(&start("Bash", &id, &id));
            if i <= RECENT {
                rows.push_str(&format!("{}\n", notice(&id, &id, "completed")));
            }
        }
        fs::write(folder.path().join("s.jsonl"), &rows).unwrap();
        let mut tasks = Observer::default();
        assert!(tasks.scan(&project, "s"));
        while tasks.scan(&project, "s") {}
        assert_eq!(tasks.offset, rows.len() as u64);
        assert_eq!(tasks.finished().count(), RECENT);
        assert_eq!(tasks.finished().next(), Some(("t1", "t1")));
        assert_eq!(tasks.live().count(), MAX_SHELLS);
    }
}
