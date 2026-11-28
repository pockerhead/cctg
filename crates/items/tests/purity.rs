const SOURCE: &str = include_str!("../src/lib.rs");
const MANIFEST: &str = include_str!("../Cargo.toml");

fn code_without_line_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
        .collect::<Vec<_>>()
        .join("\n")
}

fn contains_identifier(source: &str, identifier: &str) -> bool {
    source
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token == identifier)
}

#[test]
fn the_source_is_one_file() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let found: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(found, ["lib.rs"]);
}

#[test]
fn the_source_has_no_io_async_or_panicking_calls() {
    let code = code_without_line_comments(SOURCE);
    for forbidden in [
        "std::fs",
        "std::io",
        "std::net",
        "tokio",
        ".unwrap()",
        ".expect(",
        "panic!",
        "#[cfg(test)]",
    ] {
        assert!(!code.contains(forbidden), "src/lib.rs contains {forbidden}");
    }
    assert!(!contains_identifier(&code, "unsafe"));
}

#[test]
fn only_serde_dependencies() {
    let deps = MANIFEST.split("[dependencies]").nth(1).unwrap_or_default();
    let names: Vec<&str> = deps
        .lines()
        .map(str::trim)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split(['.', '=', ' ']).next())
        .collect();
    assert_eq!(names, ["serde", "serde_json"]);
}
