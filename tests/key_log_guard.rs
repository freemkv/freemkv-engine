//! No log line of the engine holds the value of a key. libfreemkv checks its crates the same way.

use std::path::Path;

// Names of fields that may be logged only as a text literal or as a fingerprint (`<name>_fp`).
const FORBIDDEN: [&str; 6] = [
    "title_key",
    "disc_key",
    "unit_key",
    "vuk",
    "player_key",
    "bus_key",
];
const LOG_LINES: [&str; 5] = ["debug!", "info!", "warn!", "trace!", "error!"];

fn leaks(line: &str) -> bool {
    let trimmed = line.trim_start();
    if !trimmed.contains("tracing::") && !LOG_LINES.iter().any(|m| trimmed.starts_with(m)) {
        return false;
    }
    FORBIDDEN.iter().any(|name| {
        line.split_once(name).is_some_and(|(_, after)| {
            after
                .trim_start()
                .strip_prefix('=')
                .is_some_and(|value| !value.trim_start().starts_with('"'))
        })
    })
}

fn scan(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            let lines = text.lines().enumerate().filter(|(_, line)| leaks(line));
            found.extend(lines.map(|(n, line)| format!("{}:{}: {line}", path.display(), n + 1)));
        }
    }
}

#[test]
fn no_key_bytes_in_instrumentation() {
    assert!(leaks("tracing::debug!(vuk = %hex(&vuk), \"derived\");"));
    assert!(leaks("    warn!(title_key = ?key);"));
    assert!(!leaks("debug!(vuk = \"<redacted>\");"));
    assert!(!leaks("debug!(vuk_fp = %fp(&vuk));"));
    assert!(!leaks("let vuk = derive();"));

    let mut found = Vec::new();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    scan(&src, &mut found);
    assert!(
        found.is_empty(),
        "key material logged:\n{}",
        found.join("\n")
    );
}
