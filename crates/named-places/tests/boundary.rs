//! The application reaches the engine only through `riffle::consumer`.
//!
//! This scans the package's own Rust sources. It cannot see types, so the
//! engine keeps its own proofs that `riffle::consumer` hands out nothing
//! from the layer beneath it.
use std::fs;
use std::path::{Component, Path, PathBuf};

// The lockfile reader filters engine packages by a list the engine owns.
const LOCKFILE_READER: &str = "src/support.rs";

// Spelled in pieces so that this file passes its own scan.
fn backends() -> [String; 2] {
    [["tan", "tivy"].concat(), ["rad", "dle"].concat()]
}

fn engine() -> String {
    ["rif", "fle"].concat()
}

fn package_list() -> String {
    ["ENGINE_", "PACKAGES"].concat()
}

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

// Every path into the engine crate must continue with `::consumer`.
// Text such as a dotted payload prefix or a directory name is not a path.
fn bypasses(text: &str) -> Vec<String> {
    let engine = engine();
    let allowed = "::consumer";
    let mut found = Vec::new();
    for (at, _) in text.match_indices(&engine) {
        if text[..at].chars().next_back().is_some_and(word) {
            continue;
        }
        let rest = &text[at + engine.len()..];
        let line = text[at..].lines().next().unwrap_or_default().to_owned();
        if let Some(path) = rest.strip_prefix("::") {
            let ok = rest.starts_with(allowed)
                && !rest[allowed.len()..].chars().next().is_some_and(word);
            if !ok || path.starts_with('{') {
                found.push(line);
            }
        } else if rest.starts_with(" as ") || rest.starts_with(';') {
            found.push(line);
        }
    }
    found
}

// A literal `#[path]` or include that resolves outside the package.
fn escapes(root: &Path, file: &Path, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for marker in ["#[path = \"", "include_str!(\"", "include_bytes!(\""] {
        for (at, _) in text.match_indices(marker) {
            let literal = &text[at + marker.len()..];
            let literal = &literal[..literal.find('"').unwrap()];
            let mut resolved = file.parent().unwrap().to_owned();
            for part in Path::new(literal).components() {
                match part {
                    Component::ParentDir => {
                        resolved.pop();
                    }
                    Component::Normal(name) => resolved.push(name),
                    _ => {}
                }
            }
            if !resolved.starts_with(root) {
                found.push(literal.to_owned());
            }
        }
    }
    found
}

#[test]
fn sources_reach_the_engine_only_through_the_consumer_module() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "tests"] {
        sources(&root.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty());
    let mut problems = Vec::new();
    for file in &files {
        let name = file
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        let text = fs::read_to_string(file).unwrap();
        let lower = text.to_lowercase();
        let literals: Vec<_> = backends()
            .into_iter()
            .filter(|b| lower.contains(b))
            .collect();
        let bypasses = bypasses(&text);
        for escape in escapes(root, file, &text) {
            problems.push(format!(
                "{name}: includes {escape} from outside the package"
            ));
        }
        for literal in literals {
            problems.push(format!("{name}: names {literal}"));
        }
        for line in bypasses {
            problems.push(format!("{name}: bypasses the consumer module: {line}"));
        }
        if text.contains(&package_list()) && name != LOCKFILE_READER {
            problems.push(format!("{name}: reads the engine package list"));
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn the_package_has_no_direct_backend_dependencies() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .to_lowercase();
    for name in backends() {
        assert!(!manifest.contains(&name), "manifest names {name}");
    }

    // Cargo resolves workspace inheritance, renamed packages and target tables.
    // Inspect every edge, including optional, development and build dependencies.
    // Offline is deliberate: repository tests require the locked dependency cache.
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(root)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--locked",
            "--offline",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let package = graph["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == env!("CARGO_PKG_NAME"))
        .unwrap();
    assert!(package["features"].as_object().unwrap().is_empty());
    let allowed = [
        engine(),
        "clap".into(),
        "serde".into(),
        "serde_json".into(),
        "sha2".into(),
        "tempfile".into(),
    ];
    for dep in package["dependencies"].as_array().unwrap() {
        let name = dep["name"].as_str().unwrap();
        assert!(
            allowed.iter().any(|s| s == name),
            "unexpected package: {dep}"
        );
        assert!(
            dep["rename"].is_null() && dep["kind"].is_null() && dep["optional"] == false,
            "unexpected dependency: {dep}"
        );
        if name == engine() {
            assert!(dep["features"].as_array().unwrap().is_empty());
        }
    }
}

#[test]
fn the_path_scan_tells_paths_from_text() {
    let e = engine();
    for ok in [
        format!("use {e}::consumer::{{inspect, Limits}};"),
        format!("{e}::consumer::inspect(dir)"),
        format!("const PREFIX: &str = \"{e}.named-places/1:\";"),
        format!("\"$HOME/{e}-sd\""),
        "std::env::var(\"RIFFLE_TEST_STOP\")".to_owned(),
    ] {
        assert!(bypasses(&ok).is_empty(), "{ok}");
    }
    for bad in [
        format!("use {e}::fuzzy;"),
        format!("{e}::open_opaque_index(dir)"),
        format!("use {e}::{{consumer, fuzzy}};"),
        format!("use {e}::consumers::x;"),
        format!("use {e} as engine;"),
        format!("use {e};"),
    ] {
        assert_eq!(bypasses(&bad).len(), 1, "{bad}");
    }
}
