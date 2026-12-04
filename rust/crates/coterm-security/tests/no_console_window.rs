use std::fs;
use std::path::{Path, PathBuf};

struct Exception {
    file: &'static str,
    constructor: &'static str,
    reason: &'static str,
}

/// PTY spawning is deliberately not an exception entry: `terminal/src/manager.rs`
/// uses `portable_pty::CommandBuilder`, whose children ConPTY attaches to the
/// pseudoconsole. Only std/tokio `Command::new` constructors need this guard.
const TEST_ONLY_EXCEPTIONS: &[Exception] = &[
    Exception {
        file: "rust/crates/coterm-providers/src/agent_launch.rs",
        constructor: "Command::new(\"/bin/bash\")",
        reason: "Unix-only launcher test",
    },
    Exception {
        file: "rust/crates/coterm-providers/src/agent_shims.rs",
        constructor: "Command::new(\"bash\")",
        reason: "Unix-only generated-script syntax test",
    },
    Exception {
        file: "rust/crates/coterm-providers/src/capability_detector.rs",
        constructor: "Command::new(std::env::current_exe().unwrap())",
        reason: "sanitized-environment test helper",
    },
    Exception {
        file: "rust/crates/coterm-providers/src/codex_app_server/tests.rs",
        constructor: "Command::new(\"tasklist\")",
        reason: "Windows-only process cleanup test",
    },
    Exception {
        file: "rust/crates/coterm-security/src/path_policy.rs",
        constructor: "Command::new(\"cmd\")",
        reason: "Windows-only junction test helper",
    },
    Exception {
        file: "rust/crates/coterm-voice/src/server_process.rs",
        constructor: "Command::new(\"sleep\")",
        reason: "Unix-only process lifecycle test",
    },
    Exception {
        file: "src-tauri/src/agent_api_host.rs",
        constructor: "Command::new(\"git\")",
        reason: "test repository fixture",
    },
];

#[test]
fn production_command_builders_hide_windows_consoles() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rust_files(&root.join("rust/crates"), &mut files);
    collect_rust_files(&root.join("src-tauri/src"), &mut files);
    files.sort();

    let mut violations = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&file).unwrap();
        for (offset, line) in unguarded_command_constructors(&source) {
            let statement = source[offset..]
                .split(';')
                .next()
                .expect("statement starts in source");
            if let Some(exception) = TEST_ONLY_EXCEPTIONS.iter().find(|exception| {
                exception.file == relative && statement.contains(exception.constructor)
            }) {
                let _ = exception.reason;
                continue;
            }
            violations.push(format!(
                "{relative}:{line}: add .no_console_window() to this Command::new builder chain"
            ));
        }
    }
    assert!(violations.is_empty(), "\n{}", violations.join("\n"));
}

#[test]
fn guard_rejects_an_unguarded_builder() {
    let source = r#"
        let visible = std::process::Command::new("git").output();
        let hidden = tokio::process::Command::new("git").no_console_window();
        let hidden_with_flags = Command::new("node").no_console_window_with_flags(0x200);
    "#;
    let unguarded = unguarded_command_constructors(source);
    assert_eq!(unguarded.len(), 1);
    assert_eq!(unguarded[0].1, 2);
}

fn unguarded_command_constructors(source: &str) -> Vec<(usize, usize)> {
    source
        .match_indices("Command::new(")
        .filter_map(|(offset, _)| {
            let statement = source[offset..].split(';').next()?;
            (!statement.contains(".no_console_window")).then(|| {
                let line = source[..offset]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1;
                (offset, line)
            })
        })
        .collect()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("workspace root")
}

fn collect_rust_files(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().unwrap() != "tests" {
                collect_rust_files(&path, files);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}
