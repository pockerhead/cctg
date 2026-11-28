#[test]
fn core_is_sans_io() {
    let sources = [
        include_str!("../src/lib.rs"),
        include_str!("../src/client.rs"),
        include_str!("../src/feeds.rs"),
        include_str!("../src/fleet.rs"),
        include_str!("../src/join.rs"),
        include_str!("../src/link.rs"),
        include_str!("../src/tree.rs"),
    ];
    for source in sources {
        for line in source
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("//") && *line != "#![forbid(unsafe_code)]")
        {
            for forbidden in [
                "std::fs",
                "std::net",
                "std::thread",
                "std::time",
                "tokio",
                ".unwrap()",
                ".expect(",
                "panic!",
                "unsafe",
            ] {
                assert!(
                    !line.split(" //").next().unwrap().contains(forbidden),
                    "{forbidden} in production code"
                );
            }
        }
    }
    let manifest = include_str!("../Cargo.toml");
    let dependencies: Vec<_> = manifest
        .split_once("[dependencies]\n")
        .unwrap()
        .1
        .lines()
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| {
            line.split(['.', ' ', '='])
                .next()
                .filter(|key| !key.is_empty())
        })
        .collect();
    assert_eq!(
        dependencies,
        ["cctg-front", "serde", "serde_json", "transcript"]
    );
}
