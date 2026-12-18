//! Native commands. No Telegram text is typed into the terminal. Settings
//! changed at either end are read back from thread/settings/updated.

use serde_json::{Value, json};

use super::{items, limit, rpc::Rpc};
use crate::wire::{AgentMsg, BackgroundKind, BackgroundTask};

const HELP: &str = "/status · /context · /usage · /limits · /cost
/models · /model ID · /effort LEVEL · /fast on|off · /persistent on|off
/permissions read-only|workspace|review · /permission · /approvals · /plan on|off
/steer текст · /queue [текст] · /interrupt · /cancel · /compact
/ps · /stop ID · /agents · /goal [цель] · /goal clear · /rename имя
/review [--base ВЕТКА | --commit SHA | инструкция]
/brief [N] · /full [N] · !команда (только чтение)";

const WINDOWS_NOTICE: &str = "Codex не подтвердил готовность песочницы Windows. Команды ! и смена профиля отключены. Настройте песочницу в локальном Codex и перезапустите сессию.";

#[derive(Clone, Default)]
pub(super) struct Settings {
    windows_unready: bool,
    model: String,
    effort: Option<String>,
    tier: Option<String>,
    policy: String,
    reviewer: String,
    profile: String,
    mode: String,
    pub cwd: String,
    used: Option<u64>,
    window: Option<u64>,
    total: Option<u64>,
    limits: [Option<u32>; 2],
}

fn field(data: &Value, key: &str) -> Option<String> {
    data[key].as_str().map(|s| limit(s, 128))
}

impl Settings {
    pub fn update(&mut self, data: &Value) {
        if let Some(model) = field(data, "model") {
            self.model = model;
        }
        if let Some(cwd) = data["cwd"].as_str() {
            self.cwd = cwd.to_owned();
        }
        self.effort = field(data, "effort").or_else(|| field(data, "reasoningEffort"));
        self.tier = field(data, "serviceTier");
        self.policy = field(data, "approvalPolicy").unwrap_or_else(|| "granular".into());
        self.reviewer = field(data, "approvalsReviewer").unwrap_or_default();
        self.profile = field(&data["activePermissionProfile"], "id")
            .or_else(|| field(&data["sandboxPolicy"], "type"))
            .or_else(|| field(&data["sandbox"], "type"))
            .unwrap_or_default();
        self.mode = field(&data["collaborationMode"], "mode").unwrap_or_else(|| "default".into());
    }

    pub fn tokens(&mut self, data: &Value) {
        self.used = data["last"]["totalTokens"].as_u64();
        self.window = data["modelContextWindow"].as_u64().filter(|n| *n != 0);
        self.total = data["total"]["totalTokens"].as_u64();
    }

    pub fn rate_limits(&mut self, data: &Value) {
        for key in ["primary", "secondary"] {
            let window = &data[key];
            let index = match window["windowDurationMins"].as_u64() {
                Some(300) => 0,
                Some(10080) => 1,
                _ => continue,
            };
            self.limits[index] = window["usedPercent"]
                .as_f64()
                .map(|v| v.clamp(0.0, 100.0).round() as u32);
        }
    }

    pub fn metrics(&self, session_id: String) -> AgentMsg {
        AgentMsg::StatusLine {
            session_id,
            model: Some(format!(
                "{}{}",
                self.model,
                if self.fast() { " · Fast" } else { "" }
            )),
            effort: self.effort.clone(),
            context: self.used.zip(self.window).map(|(used, max)| {
                (used.saturating_mul(100).saturating_add(max / 2) / max).min(100) as u32
            }),
            five_hour: self.limits[0],
            seven_day: self.limits[1],
            seven_day_window: None,
            limits_stale: None,
        }
    }

    fn fast(&self) -> bool {
        matches!(self.tier.as_deref(), Some("priority" | "fast"))
    }

    fn permissions(&self) -> String {
        format!(
            "Профиль {}\nПодтверждения {} · {}\n{}",
            self.profile,
            self.policy,
            self.reviewer,
            if self.windows_unready {
                WINDOWS_NOTICE
            } else {
                "/permissions read-only | workspace | review\nВ режиме review запросы проверяет Codex. В остальных режимах решаете вы."
            }
        )
    }

    fn panel(&self) -> String {
        let number = |n: Option<u64>| n.map_or("—".to_owned(), |v| v.to_string());
        let percent = |n: Option<u32>| n.map_or("—".to_owned(), |v| format!("{v}%"));
        format!(
            "Codex · {} · {}\nРежим {} · Fast {}\n{}\nКонтекст {} / {} токенов\nВсего {} токенов\nИспользовано за 5 ч {} · 7 дн {}",
            self.model,
            self.effort.as_deref().unwrap_or("default"),
            self.mode,
            if self.fast() { "on" } else { "off" },
            self.permissions(),
            number(self.used),
            number(self.window),
            number(self.total),
            percent(self.limits[0]),
            percent(self.limits[1]),
        )
    }

    async fn apply(&self, rpc: &Rpc, change: Value) -> Option<String> {
        rpc.call("thread/settings/update", change).await?;
        Some("Codex принял настройки для следующих ходов. Текущее состояние в /status.".into())
    }

    /// In 0.179 even a command with permissionProfile=:read-only can write
    /// on Windows without a configured OS sandbox. Never fall back to a
    /// plain shell, and do not claim a profile switch protects that device.
    pub async fn check_sandbox(&mut self, rpc: &Rpc, command: &str) -> Result<(), &'static str> {
        if cfg!(windows) {
            let protected = command.starts_with('!') || crate::keys::permission_command(command);
            if protected
                || matches!(
                    command,
                    "/status" | "/context" | "/usage" | "/limits" | "/cost"
                )
            {
                self.windows_unready = !rpc
                    .call("windowsSandbox/readiness", json!({}))
                    .await
                    .is_some_and(|reply| reply["status"] == "ready");
                if protected && self.windows_unready {
                    return Err(WINDOWS_NOTICE);
                }
            }
        }
        Ok(())
    }

    pub async fn run(
        &mut self,
        rpc: &Rpc,
        command: &str,
        active: Option<&str>,
        agents: &str,
    ) -> Option<String> {
        let (name, args) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let args = args.trim();
        let reply = match (name, args) {
            ("/help", _) => HELP.into(),
            ("/status" | "/context", "") => self.panel(),
            ("/usage" | "/limits" | "/cost", "") => {
                if let Some(reply) = rpc.call("account/rateLimits/read", json!({})).await {
                    self.rate_limits(&reply["rateLimits"]);
                }
                self.panel()
            }
            ("/model" | "/models", "") => {
                let models = catalog(rpc).await?;
                let mut lines = vec![format!("Текущая модель {}", self.model)];
                for model in models {
                    let efforts = efforts(&model).join(", ");
                    let fast = if supports_fast(&model) {
                        " · Fast"
                    } else {
                        ""
                    };
                    lines.push(format!("{} · {efforts}{fast}", model["model"].as_str()?));
                }
                lines.join("\n")
            }
            ("/model", model) => {
                let models = catalog(rpc).await?;
                let Some(next) = models
                    .iter()
                    .find(|m| m["model"] == model || m["id"] == model)
                else {
                    return Some("Модель недоступна. Список в /models.".into());
                };
                let mut change = json!({"model":next["model"]});
                if self
                    .effort
                    .as_deref()
                    .is_some_and(|e| !efforts(next).contains(&e))
                {
                    change["effort"] = next["defaultReasoningEffort"].clone();
                }
                if self.fast() && !supports_fast(next) {
                    change["serviceTier"] = Value::Null;
                }
                return self.apply(rpc, change).await;
            }
            ("/effort" | "/persistent" | "/fast", "") => self.panel(),
            ("/effort" | "/persistent" | "/fast", value) => {
                let models = catalog(rpc).await?;
                let model = models.iter().find(|m| m["model"] == self.model)?;
                if name == "/fast" {
                    let tier = match value {
                        "on" if supports_fast(model) => json!("priority"),
                        "off" => Value::Null,
                        _ => {
                            return Some(
                                "Проверьте поддержку Fast и укажите /fast on или /fast off.".into(),
                            );
                        }
                    };
                    return self.apply(rpc, json!({"serviceTier":tier})).await;
                }
                let requested = match (name, value) {
                    ("/persistent", "on") => "persistent",
                    ("/persistent", "off") => model["defaultReasoningEffort"].as_str()?,
                    ("/effort", e) => e,
                    _ => return Some("/persistent on | off".into()),
                };
                if !efforts(model).contains(&requested) {
                    return Some(format!(
                        "Доступно для {} — {}",
                        self.model,
                        efforts(model).join(", ")
                    ));
                }
                return self.apply(rpc, json!({"effort":requested})).await;
            }
            ("/plan", "on" | "off") => {
                return self.apply(rpc,json!({"collaborationMode":{
                    "mode":if args == "on" {"plan"} else {"default"},
                    "settings":{"model":self.model,"reasoning_effort":self.effort,"developer_instructions":null}
                }})).await;
            }
            ("/permissions" | "/permission", "") => self.permissions(),
            ("/permissions" | "/permission", mode) => {
                let Some(change) = permission_settings(mode) else {
                    return Some(self.permissions());
                };
                return self.apply(rpc, change).await;
            }
            ("/compact", "") => {
                rpc.call("thread/compact/start", json!({})).await?;
                "Сжатие контекста запрошено.".into()
            }
            ("/rename", title) if !title.is_empty() => {
                rpc.call("thread/name/set", json!({"name":title})).await?;
                format!("Имя изменено на {title}")
            }
            ("/goal", "") => {
                let data = rpc.call("thread/goal/get", json!({})).await?;
                data["goal"]["objective"]
                    .as_str()
                    .unwrap_or("Цель не задана.")
                    .to_owned()
            }
            ("/goal", "clear") => {
                rpc.call("thread/goal/clear", json!({})).await?;
                "Цель удалена.".into()
            }
            ("/goal", objective) => {
                rpc.call("thread/goal/set", json!({"objective":objective}))
                    .await?;
                "Цель установлена.".into()
            }
            ("/agents", "") => {
                if agents.is_empty() {
                    "Активных субагентов нет.".into()
                } else {
                    agents.into()
                }
            }
            ("/ps", "") => {
                let tasks = shells(rpc).await?;
                if tasks.is_empty() {
                    "Фоновых команд нет.".into()
                } else {
                    tasks
                        .iter()
                        .map(|t| {
                            format!("{} · {}", t.id, t.description.as_deref().unwrap_or("Shell"))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            ("/stop", id) if !id.is_empty() => {
                let data = rpc
                    .call(
                        "thread/backgroundTerminals/terminate",
                        json!({"processId":id}),
                    )
                    .await?;
                if data["terminated"] == true {
                    "Процесс остановлен.".into()
                } else {
                    "Процесс уже не работает.".into()
                }
            }
            ("/interrupt" | "/cancel", "") => {
                let Some(turn) = active else {
                    return Some("Нет активного хода.".into());
                };
                rpc.call("turn/interrupt", json!({"turnId":turn})).await?;
                "Остановка запрошена.".into()
            }
            ("/queue", "") => {
                let data = rpc.call("thread/queue/list", json!({})).await?;
                format!("В очереди {}", data["data"].as_array()?.len())
            }
            _ if command.starts_with('!') => {
                // thread/shellCommand bypasses the thread sandbox in 0.179.
                // Keep remote terminal checks in the read-only sandbox.
                let text = &command[1..];
                let argv = if cfg!(windows) {
                    json!([
                        "powershell.exe",
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        text
                    ])
                } else {
                    json!(["/bin/sh", "-c", text])
                };
                let mut params = json!({
                    "command":argv,"permissionProfile":":read-only","cwd":self.cwd,
                    "timeoutMs":10000
                });
                // The Windows sandbox rejects a custom capture limit.
                if !cfg!(windows) {
                    params["outputBytesCap"] = json!(3000);
                }
                let data = rpc.call("command/exec", params).await?;
                let output = format!(
                    "{}{}",
                    data["stdout"].as_str().unwrap_or_default(),
                    data["stderr"].as_str().unwrap_or_default()
                );
                format!(
                    "exit {}\n{}",
                    data["exitCode"],
                    limit(items::tool_text(&output), 3000)
                )
            }
            _ => format!("Команда не поддерживается через app-server.\n{HELP}"),
        };
        Some(limit(&reply, 12_000))
    }
}

/// Native inline review targets. No part of the argument is a shell line.
pub(super) fn review_target(args: &str) -> Option<Value> {
    let args = args.trim();
    if matches!(args, "" | "--uncommitted") {
        return Some(json!({"type":"uncommittedChanges"}));
    }
    if let Some(branch) = args.strip_prefix("--base ").map(str::trim) {
        return (!branch.is_empty()
            && !branch.starts_with('-')
            && !branch.contains(char::is_whitespace))
        .then(|| json!({"type":"baseBranch","branch":branch}));
    }
    if let Some(sha) = args.strip_prefix("--commit ").map(str::trim) {
        return ((7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| json!({"type":"commit","sha":sha,"title":null}));
    }
    (!args.starts_with('-')).then(|| json!({"type":"custom","instructions":args}))
}

fn permission_settings(value: &str) -> Option<Value> {
    let (profile, reviewer) = match value {
        "read-only" => (":read-only", "user"),
        "workspace" | "default" => (":workspace", "user"),
        "review" => (":workspace", "auto_review"),
        _ => return None,
    };
    Some(json!({"permissions":profile,"approvalPolicy":"on-request","approvalsReviewer":reviewer}))
}

fn efforts(model: &Value) -> Vec<&str> {
    model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["reasoningEffort"].as_str())
        .collect()
}

fn supports_fast(model: &Value) -> bool {
    model["serviceTiers"]
        .as_array()
        .is_some_and(|tiers| tiers.iter().any(|t| t["id"] == "priority"))
        || model["additionalSpeedTiers"]
            .as_array()
            .is_some_and(|tiers| tiers.iter().any(|t| t == "fast"))
}

async fn catalog(rpc: &Rpc) -> Option<Vec<Value>> {
    let mut models = vec![];
    let mut cursor = Value::Null;
    for _ in 0..10 {
        let mut reply = rpc
            .call(
                "model/list",
                json!({"limit":100,"cursor":cursor,"includeHidden":false}),
            )
            .await?;
        models.append(reply["data"].as_array_mut()?);
        cursor = reply["nextCursor"].take();
        if cursor.is_null() {
            return Some(models);
        }
    }
    None
}

/// An error, partial page or unsupported API is never an empty snapshot.
pub(super) async fn shells(rpc: &Rpc) -> Option<Vec<BackgroundTask>> {
    let mut tasks = Vec::new();
    let mut cursor = Value::Null;
    for _ in 0..16 {
        let data = rpc
            .call(
                "thread/backgroundTerminals/list",
                json!({"cursor":cursor,"limit":100}),
            )
            .await?;
        for entry in data["data"].as_array()? {
            let id = entry["processId"]
                .as_str()
                .filter(|s| crate::background::is_task_id(s))?;
            if !tasks.iter().any(|t: &BackgroundTask| t.id == id) {
                let command = entry["command"].as_str().unwrap_or("Shell");
                tasks.push(BackgroundTask {
                    id: id.to_owned(),
                    kind: BackgroundKind::Shell,
                    description: crate::background::clean_label(items::tool_text(command)),
                    agent_type: None,
                });
            }
        }
        cursor = data["nextCursor"].clone();
        if cursor.is_null() {
            return Some(tasks);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn review_targets_match_the_native_shape_and_fail_closed_on_invalid_options() {
        assert_eq!(review_target("").unwrap()["type"], "uncommittedChanges");
        assert_eq!(review_target("--uncommitted"), review_target(""));
        assert_eq!(review_target("--commit a16c02e").unwrap()["sha"], "a16c02e");
        assert_eq!(
            review_target("--base release/1").unwrap()["branch"],
            "release/1"
        );
        assert_eq!(
            review_target("check a race").unwrap()["instructions"],
            "check a race"
        );
        for bad in [
            "--base",
            "--base --bad",
            "--base x y",
            "--commit BAD",
            "--other",
        ] {
            assert!(review_target(bad).is_none());
        }
    }

    #[test]
    fn permission_presets_never_request_unrestricted_access() {
        for name in ["read-only", "workspace", "review"] {
            let p = permission_settings(name).unwrap();
            assert_eq!(p["approvalPolicy"], "on-request");
            assert!(matches!(
                p["permissions"].as_str(),
                Some(":workspace" | ":read-only")
            ));
        }
        for name in [
            "never",
            "bypass",
            "full-access",
            "danger-full-access",
            "custom",
        ] {
            assert!(permission_settings(name).is_none());
        }
    }

    #[test]
    fn percentages_are_used_and_unsupported_windows_are_not_weekly() {
        let mut settings = Settings::default();
        settings.tokens(&json!({"modelContextWindow":1000,"last":{"totalTokens":413}}));
        settings.rate_limits(
            &json!({"primary":{"usedPercent":20.4,"windowDurationMins":300},
            "secondary":{"usedPercent":54.0,"windowDurationMins":1440}}),
        );
        assert!(matches!(
            settings.metrics("s".into()),
            AgentMsg::StatusLine {
                context: Some(41),
                five_hour: Some(20),
                seven_day: None,
                ..
            }
        ));
    }
}
