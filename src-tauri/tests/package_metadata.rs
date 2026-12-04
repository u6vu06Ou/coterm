//! Release metadata is a compatibility boundary, not incidental JSON.
//!
//! The Linux bundles must contain only the explicitly reviewed runtime
//! resources. In particular, never inherit Electron's broad `files` list or
//! accidentally ship user/provider configuration and Windows-only helpers.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use serde_json::{Map, Value};

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("src-tauri has a repository parent")
        .canonicalize()
        .expect("canonicalize repository root")
}

fn manifest_path(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn resource_map(configuration: &Value) -> &Map<String, Value> {
    configuration["bundle"]["resources"]
        .as_object()
        .expect("bundle.resources is an explicit source-to-destination map")
}

#[test]
fn browser_sidecar_is_a_default_feature_but_live_voice_remains_opt_in() {
    let manifest = fs::read_to_string(manifest_path("Cargo.toml")).expect("read Cargo.toml");
    let features = manifest
        .split_once("[features]")
        .and_then(|(_, remainder)| remainder.split("\n[").next())
        .expect("feature section");
    let default = features
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("default ="))
        .expect("default feature declaration");
    assert_eq!(
        default, "default = [\"browser-sidecar\"]",
        "release builds must include browser automation without enabling live voice"
    );
}

#[test]
fn package_versions_identity_and_desktop_metadata_match() {
    let tauri = read_json(&manifest_path("tauri.conf.json"));
    let npm = read_json(&repository_root().join("package.json"));
    let expected_version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        npm.get("main"),
        None,
        "retired Electron entry must stay absent"
    );
    assert_eq!(
        npm.get("build"),
        None,
        "electron-builder metadata must stay absent"
    );
    assert_eq!(npm["scripts"]["dev"], "tauri dev");
    assert_eq!(npm["scripts"]["test:e2e"], "npm run test:tauri:e2e");
    for name in ["tauri:build", "tauri:build:linux"] {
        assert_eq!(npm["scripts"][name], "tsx scripts/tauri-dist.ts");
    }
    assert_eq!(
        npm["scripts"]["build:unpack"],
        "tsx scripts/tauri-dist.ts --no-bundle"
    );
    assert!(npm["scripts"]["postinstall"].is_null());
    for fixture_only in ["electron", "@lydell/node-pty"] {
        assert!(npm["dependencies"][fixture_only].is_null());
        assert!(npm["devDependencies"][fixture_only].is_string());
    }
    for retired in [
        "electron-vite",
        "electron-builder",
        "electron-log",
        "electron-store",
    ] {
        assert!(npm["dependencies"][retired].is_null());
        assert!(npm["devDependencies"][retired].is_null());
    }

    assert_eq!(tauri["productName"], "Coterm");
    assert_eq!(tauri["version"], expected_version);
    assert_eq!(npm["version"], expected_version);
    assert_eq!(tauri["identifier"], "io.coterm.app");
    assert_eq!(tauri["app"]["enableGTKAppId"], true);
    assert_eq!(tauri["bundle"]["publisher"], npm["author"]);
    assert_eq!(
        tauri["bundle"]["homepage"],
        "https://github.com/u6vu06Ou/coterm"
    );
    assert_eq!(tauri["bundle"]["license"], npm["license"]);
    assert!(
        tauri["build"]["beforeBuildCommand"]
            .as_str()
            .is_some_and(|command| command.contains("npm run build:browser-sidecar")
                && command.contains("npm run build:live-voice-sidecar")),
        "packaging must rebuild both generated sidecars"
    );
    assert_eq!(tauri["bundle"]["category"], "DeveloperTool");
    assert_eq!(
        tauri["bundle"]["shortDescription"],
        "Workspace for coding agents, conversations, and terminal panes."
    );
    assert!(
        tauri["bundle"]["longDescription"]
            .as_str()
            .is_some_and(|description| description.len() > 40),
        "Debian packages need a useful long description"
    );
    assert_eq!(tauri["bundle"]["linux"]["deb"]["section"], "devel");
    assert_eq!(tauri["bundle"]["linux"]["deb"]["priority"], "optional");

    // Keep platform targets separate: Linux packaging must not acquire RPM
    // tooling merely because Windows retains its native installer targets.
    let linux = read_json(&manifest_path("tauri.linux.conf.json"));
    assert_eq!(
        linux["bundle"]["targets"],
        serde_json::json!(["deb", "appimage"])
    );
    let linux_resources = resource_map(&linux);
    assert_eq!(linux_resources.len(), 2);
    assert_eq!(
        linux_resources
            .get("../node_modules/@anthropic-ai/claude-agent-sdk-linux-x64")
            .and_then(Value::as_str),
        Some("claude-agent-sdk/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64")
    );
    assert_eq!(
        linux_resources
            .get("../node_modules/@livekit/rtc-ffi-bindings-linux-x64-gnu")
            .and_then(Value::as_str),
        Some("live-voice/node_modules/@livekit/rtc-ffi-bindings-linux-x64-gnu")
    );

    let windows = read_json(&manifest_path("tauri.windows.conf.json"));
    let windows_resources = resource_map(&windows);
    assert_eq!(windows_resources.len(), 1);
    assert_eq!(
        windows_resources
            .get("../node_modules/@livekit/rtc-ffi-bindings-win32-x64-msvc")
            .and_then(Value::as_str),
        Some("live-voice/node_modules/@livekit/rtc-ffi-bindings-win32-x64-msvc")
    );
}

#[test]
fn beta_overlay_preserves_channel_identity_and_shared_native_resources() {
    let base = read_json(&manifest_path("tauri.conf.json"));
    let windows = read_json(&manifest_path("tauri.windows.conf.json"));
    let beta = read_json(&manifest_path("tauri.beta.conf.json"));
    assert_eq!(base["identifier"], "io.coterm.app");
    assert_eq!(base["productName"], "Coterm");
    assert_eq!(beta["identifier"], "io.coterm.app.beta");
    assert_eq!(beta["productName"], "Coterm Beta");
    assert!(beta.get("bundle").is_none());
    let nsis = &windows["bundle"]["windows"]["nsis"];
    assert_eq!(nsis["installMode"], "currentUser");
    assert!(nsis.get("installerHooks").is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_agent_sdk_has_its_native_x86_64_executable() {
    let root = repository_root();
    let package = root.join("node_modules/@anthropic-ai/claude-agent-sdk-linux-x64");
    let metadata = read_json(&package.join("package.json"));
    assert_eq!(metadata["os"], serde_json::json!(["linux"]));
    assert_eq!(metadata["cpu"], serde_json::json!(["x64"]));
    assert_eq!(metadata["libc"], serde_json::json!(["glibc"]));

    use std::io::Read as _;
    let mut header = [0_u8; 20];
    std::fs::File::open(package.join("claude"))
        .expect("open Linux Agent SDK native CLI")
        .read_exact(&mut header)
        .expect("read Linux Agent SDK native CLI header");
    assert_eq!(&header[..4], b"\x7fELF");
    assert_eq!(header[4], 2, "native Agent SDK CLI must be 64-bit");
    assert_eq!(header[5], 1, "native Agent SDK CLI must be little-endian");
    assert_eq!(u16::from_le_bytes([header[18], header[19]]), 62);
}

#[test]
fn bundle_resources_are_allowlisted_and_exclude_legacy_or_private_files() {
    let tauri = read_json(&manifest_path("tauri.conf.json"));
    let resources = resource_map(&tauri);
    let expected = [
        (
            "../node_modules/smol-toml/dist/index.cjs",
            "codex-team/smol-toml.cjs",
        ),
        ("../tools/codex-team/bridge.mjs", "codex-team/bridge.mjs"),
        (
            "../tools/codex-team/capabilities.mjs",
            "codex-team/capabilities.mjs",
        ),
        (
            "../tools/codex-team/team_bus.mjs",
            "codex-team/team_bus.mjs",
        ),
        (
            "../tools/codex-team/codex-team.config.toml.example",
            "codex-team/codex-team.config.toml.example",
        ),
        ("../tools/coterm-at/SKILL.md", "coterm-at/SKILL.md"),
        (
            "../tools/coterm-at/agents-block.md",
            "coterm-at/agents-block.md",
        ),
        (
            "../tools/claude-agent-sdk-sidecar.mjs",
            "claude-agent-sdk/claude-agent-sdk-sidecar.mjs",
        ),
        (
            "../node_modules/@anthropic-ai/claude-agent-sdk",
            "claude-agent-sdk/node_modules/@anthropic-ai/claude-agent-sdk",
        ),
        ("../out/browser-sidecar.mjs", "browser/browser-sidecar.mjs"),
        (
            "../node_modules/playwright",
            "browser/node_modules/playwright",
        ),
        (
            "../node_modules/playwright-core",
            "browser/node_modules/playwright-core",
        ),
        (
            "../out/live-voice-sidecar.mjs",
            "live-voice/live-voice-sidecar.mjs",
        ),
        (
            "../node_modules/@livekit/rtc-ffi-bindings",
            "live-voice/node_modules/@livekit/rtc-ffi-bindings",
        ),
        (
            "../node_modules/@bufbuild/protobuf",
            "live-voice/node_modules/@bufbuild/protobuf",
        ),
    ];

    assert_eq!(
        resources.len(),
        expected.len(),
        "new runtime resources require an explicit packaging review"
    );
    for (source, destination) in expected {
        assert_eq!(
            resources.get(source).and_then(Value::as_str),
            Some(destination)
        );
        let source_path = manifest_path(source);
        // The sidecar bundle is generated by bundle.beforeBuildCommand, so a
        // clean `cargo test --workspace` need not have `out/` yet. The Linux
        // bundle verifier still byte-compares the packaged file to that build.
        if !source.starts_with("../out/") || source_path.exists() {
            let source_path = source_path
                .canonicalize()
                .unwrap_or_else(|error| panic!("missing resource {source}: {error}"));
            assert!(source_path.starts_with(repository_root()));
            assert!(source_path.exists());
        }

        let destination_path = Path::new(destination);
        assert!(!destination_path.is_absolute());
        assert!(
            destination_path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
            "invalid resource destination: {destination}"
        );

        let normalized = source.to_ascii_lowercase();
        for forbidden in [
            "/out/main/",
            "/out/preload/",
            "electron",
            "voltdir",
            ".exe",
            ".env",
            "profiles.json",
            "remote-config.json",
            "credentials",
            "secret",
        ] {
            assert!(
                !normalized.contains(forbidden),
                "resource {source} unexpectedly matches forbidden pattern {forbidden}"
            );
        }
    }
    assert_eq!(tauri["bundle"].get("externalBin"), None);
}

#[test]
fn bundle_icons_exist_and_have_expected_formats() {
    let tauri = read_json(&manifest_path("tauri.conf.json"));
    let icons = tauri["bundle"]["icon"]
        .as_array()
        .expect("bundle icon list");
    assert_eq!(icons.len(), 2);

    let png = fs::read(manifest_path("../resources/icon.png")).expect("read PNG icon");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(&png[12..16], b"IHDR");
    assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 256);
    assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 256);

    let ico = fs::read(manifest_path("../resources/icon.ico")).expect("read Windows icon");
    assert!(ico.starts_with(&[0, 0, 1, 0]));
    assert!(ico.len() > 22);
}
