//! Deterministic synthetic conversation: the mix of message shapes a real session has
//! (one-liners, long Cyrillic paragraphs, Japanese, code fences, tables, unbreakable strings,
//! links, tool calls), so the list is measured on mixed row heights. No dependency on cctg's
//! `transcript` crate.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    OneLiner,
    Cyrillic,
    Japanese,
    Code,
    Table,
    LongWord,
    Links,
    Tool,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::OneLiner,
        Kind::Cyrillic,
        Kind::Japanese,
        Kind::Code,
        Kind::Table,
        Kind::LongWord,
        Kind::Links,
        Kind::Tool,
    ];

    /// Relative weight of each kind in the generated mix (sums to 100).
    pub fn weight(self) -> u64 {
        match self {
            Kind::OneLiner => 25,
            Kind::Cyrillic => 15,
            Kind::Japanese => 8,
            Kind::Code => 15,
            Kind::Table => 6,
            Kind::LongWord => 4,
            Kind::Links => 7,
            Kind::Tool => 20,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: String,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub id: String,
    pub role: Role,
    pub kind: Kind,
    pub text: String,
    pub tools: Vec<ToolCall>,
}

/// SplitMix64: tiny, deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below((hi - lo + 1) as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }

    fn kind(&mut self) -> Kind {
        let mut roll = self.below(100);
        for kind in Kind::ALL {
            if roll < kind.weight() {
                return kind;
            }
            roll -= kind.weight();
        }
        Kind::OneLiner
    }
}

const ONE_LINERS: &[&str] = &[
    "Готово, тесты зелёные.",
    "Run the headless snapshot again, please.",
    "Посмотри, почему падает CI на macOS.",
    "OK, merging after review.",
    "Сделай коммит и не пушь пока.",
    "What does the hub log say about slot #2?",
];

const CYRILLIC: &[&str] = &[
    "Тема это слот, а не сессия: новая сессия в папке занимает первый свободный слот, поэтому число тем равно максимальной параллельности по папке.",
    "Сообщения, пришедшие в мёртвую сессию, буферятся на стороне hub, до пятидесяти штук, старые выкидываются с одним предупреждением.",
    "Агент держит TCP-соединение с hub и прокидывает inbound в сессию как уведомление канала, а ответы идут обратно через инструмент reply.",
    "Субагенты и вложенные запуски не получают своей темы, они живут внутри темы родителя свёрнутыми блоками.",
    "Разбивка под лимит Telegram считается в UTF-16 и никогда не режет графем-кластер посередине.",
];

const JAPANESE: &[&str] = &[
    "日本語の入力テストです。変換候補を選んでから確定してください。",
    "このセッションは終了しました。再開するにはボタンを押してください。",
    "スクロールしても描画が滑らかであることを確認します。",
    "東京の天気は晴れ、気温は二十度です。",
];

const LINKS: &[&str] = &[
    "See https://github.com/anomalyco/rune and the [channels reference](https://code.claude.com/docs/en/channels-reference).",
    "Docs: [Bot API](https://core.telegram.org/bots/api), www.rust-lang.org and <https://docs.rs/wgpu>.",
];

const TOOLS: &[&str] = &["Bash", "Read", "Edit", "Grep", "Write", "Agent"];

fn cyrillic(r: &mut Rng) -> String {
    let lines = r.range(30, 45);
    let mut out = String::new();
    for i in 0..lines {
        out.push_str(r.pick(CYRILLIC));
        out.push(if i % 6 == 5 { '\n' } else { ' ' });
        if i % 6 == 5 {
            out.push('\n');
        }
    }
    out
}

fn japanese(r: &mut Rng) -> String {
    let n = r.range(2, 6);
    (0..n)
        .map(|_| r.pick(JAPANESE))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn code(r: &mut Rng) -> String {
    let lines = r.range(5, 200);
    match r.below(3) {
        0 => {
            let mut s = String::from("Here is the change:\n\n```rust\n");
            for i in 0..lines {
                s.push_str(&format!(
                    "    let slot_{i} = registry.slot(device, folder, {i}).unwrap_or_default();\n"
                ));
            }
            s.push_str("```\n");
            s
        }
        1 => {
            let mut s = String::from("```json\n{\n");
            for i in 0..lines {
                let comma = if i + 1 == lines { "" } else { "," };
                s.push_str(&format!(
                    "  \"key_{i}\": {{ \"session\": \"s{i:04}\", \"ordinal\": {} }}{comma}\n",
                    i % 3 + 1
                ));
            }
            s.push_str("}\n```\n");
            s
        }
        _ => {
            let mut s = String::from(
                "```diff\n--- a/crates/hub/src/slots.rs\n+++ b/crates/hub/src/slots.rs\n@@ -1,4 +1,4 @@\n",
            );
            for i in 0..lines {
                let sign = ["-", "+", " "][i % 3];
                s.push_str(&format!(
                    "{sign}    topics.insert({i}, Topic::new(\"slot {i}\"));\n"
                ));
            }
            s.push_str("```\n");
            s
        }
    }
}

fn table(r: &mut Rng) -> String {
    let rows = r.range(3, 12);
    let mut s = String::from("| slot | device | folder | state |\n|---:|:---|:---|:---:|\n");
    for i in 0..rows {
        let state = ["live", "ended", "waiting", "no channel"][i % 4];
        s.push_str(&format!(
            "| #{} | host-{} | dev/project-{} | {state} |\n",
            i + 1,
            i % 3,
            i * 7
        ));
    }
    s
}

fn long_word(r: &mut Rng) -> String {
    let n = r.range(200, 600);
    let mut s = String::from("Hash: ");
    for i in 0..n {
        s.push(char::from(b'a' + ((i * 7 + n) % 26) as u8));
    }
    s
}

fn tool(r: &mut Rng, msg: usize) -> ToolCall {
    let name = r.pick(TOOLS);
    let out_lines = r.range(1, 40);
    let output = (0..out_lines)
        .map(|i| format!("line {i}: ok  test slots::reuse_{i} ... passed"))
        .collect::<Vec<_>>()
        .join("\n");
    ToolCall {
        id: format!("{msg}"),
        name: name.to_string(),
        input: format!(
            "{{\"command\": \"cargo test -p hub slots::reuse_{msg}\", \"description\": \"Run slot reuse tests\"}}"
        ),
        output,
    }
}

/// `n` messages, the same for the same `seed`.
pub fn fixture(n: usize, seed: u64) -> Vec<Msg> {
    let mut r = Rng(seed);
    (0..n)
        .map(|i| {
            let kind = r.kind();
            let role = if kind == Kind::OneLiner && i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            let (text, tools) = match kind {
                Kind::OneLiner => (r.pick(ONE_LINERS).to_string(), Vec::new()),
                Kind::Cyrillic => (cyrillic(&mut r), Vec::new()),
                Kind::Japanese => (japanese(&mut r), Vec::new()),
                Kind::Code => (code(&mut r), Vec::new()),
                Kind::Table => (table(&mut r), Vec::new()),
                Kind::LongWord => (long_word(&mut r), Vec::new()),
                Kind::Links => (r.pick(LINKS).to_string(), Vec::new()),
                Kind::Tool => ("Running the tests.".to_string(), vec![tool(&mut r, i)]),
            };
            Msg {
                id: format!("{i:05}"),
                role,
                kind,
                text,
                tools,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_is_deterministic() {
        assert_eq!(fixture(500, 7), fixture(500, 7));
        assert_ne!(fixture(500, 7), fixture(500, 8));
    }

    #[test]
    fn fixture_mix() {
        let msgs = fixture(5000, 7);
        for kind in Kind::ALL {
            let share =
                msgs.iter().filter(|m| m.kind == kind).count() as f64 / msgs.len() as f64 * 100.0;
            let want = kind.weight() as f64;
            assert!(
                (share - want).abs() <= 3.0,
                "{kind:?}: {share:.1}% of 5000, generator weight {want}%"
            );
        }
        assert!(
            msgs.iter()
                .any(|m| m.kind == Kind::Cyrillic && m.text.lines().count() >= 5)
        );
        assert!(
            msgs.iter()
                .all(|m| (m.kind == Kind::Tool) == !m.tools.is_empty())
        );
    }
}
