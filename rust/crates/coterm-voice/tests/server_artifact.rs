use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use coterm_voice::server_artifact::{
    LIVEKIT_SERVER_LINUX_ARCHIVE_SHA256, LIVEKIT_SERVER_LINUX_EXE_SHA256,
    LIVEKIT_SERVER_WINDOWS_EXE_SHA256, LIVEKIT_SERVER_WINDOWS_ZIP_SHA256,
    LiveVoiceServerArchiveDownload, LiveVoiceServerArchiveKind, LiveVoiceServerArtifact,
    LiveVoiceServerArtifactPins, LiveVoiceServerPlatform, sha256_hex,
};
use flate2::Compression;
use flate2::write::GzEncoder;
use uuid::Uuid;

const FAKE_EXE: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8];

fn fixture_dir() -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target")
        .join("voice-artifact-tests")
        .join(Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).expect("fixture directory");
    directory
}

fn fake_zip(executable_name: &str, executable: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer
        .start_file(executable_name, options)
        .expect("zip entry");
    writer.write_all(executable).expect("zip bytes");
    writer
        .start_file("LICENSE", options)
        .expect("license entry");
    writer.write_all(&[0]).expect("license bytes");
    writer.finish().expect("zip finish").into_inner()
}

fn fake_tar_gzip(executable_name: &str, executable: &[u8]) -> Vec<u8> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(executable.len() as u64);
    header.set_cksum();
    archive
        .append_data(&mut header, executable_name, executable)
        .expect("tar executable");
    archive
        .into_inner()
        .expect("tar finish")
        .finish()
        .expect("gzip finish")
}

struct FakeDownload {
    response: Result<Vec<u8>, String>,
    calls: AtomicUsize,
}

#[async_trait]
impl LiveVoiceServerArchiveDownload for FakeDownload {
    async fn download(&self, _url: &str) -> Result<Vec<u8>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.response.clone()
    }
}

fn pins(
    platform: LiveVoiceServerPlatform,
    archive: &[u8],
    executable: &[u8],
) -> LiveVoiceServerArtifactPins {
    let mut pins = platform.pins();
    pins.archive_url = "test://pinned-release".to_owned();
    pins.archive_sha256 = sha256_hex(archive);
    pins.executable_sha256 = sha256_hex(executable);
    pins
}

fn make_artifact(
    directory: &Path,
    platform: LiveVoiceServerPlatform,
    pins: LiveVoiceServerArtifactPins,
    response: Result<Vec<u8>, String>,
) -> (LiveVoiceServerArtifact, Arc<FakeDownload>) {
    let downloader = Arc::new(FakeDownload {
        response,
        calls: AtomicUsize::new(0),
    });
    let artifact =
        LiveVoiceServerArtifact::with_dependencies(directory, platform, pins, downloader.clone());
    (artifact, downloader)
}

#[test]
fn production_pins_cover_both_64_hex_hashes_per_supported_platform() {
    for hash in [
        LIVEKIT_SERVER_WINDOWS_ZIP_SHA256,
        LIVEKIT_SERVER_WINDOWS_EXE_SHA256,
        LIVEKIT_SERVER_LINUX_ARCHIVE_SHA256,
        LIVEKIT_SERVER_LINUX_EXE_SHA256,
    ] {
        assert_eq!(hash.len(), 64);
        assert!(
            hash.bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
    }
    assert_eq!(
        LiveVoiceServerPlatform::LinuxX86_64.pins().executable_name,
        "livekit-server"
    );
    assert_eq!(
        LiveVoiceServerPlatform::WindowsX86_64
            .pins()
            .executable_name,
        "livekit-server.exe"
    );
}

#[tokio::test]
async fn valid_existing_executable_is_reused_without_downloading() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::WindowsX86_64;
    std::fs::write(directory.join("livekit-server.exe"), FAKE_EXE).expect("existing artifact");
    let archive = fake_zip("livekit-server.exe", FAKE_EXE);
    let (artifact, downloader) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    let result = artifact.ensure().await.expect("valid existing artifact");
    assert_eq!(result, directory.join("livekit-server.exe"));
    assert_eq!(downloader.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn windows_zip_is_verified_and_installed() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::WindowsX86_64;
    let archive = fake_zip("livekit-server.exe", FAKE_EXE);
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    artifact.ensure().await.expect("valid Windows archive");
    assert_eq!(
        std::fs::read(directory.join("livekit-server.exe")).expect("installed"),
        FAKE_EXE
    );
}

#[cfg(unix)]
#[tokio::test]
async fn linux_tar_gzip_is_verified_installed_and_executable() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::LinuxX86_64;
    let archive = fake_tar_gzip("livekit-server", FAKE_EXE);
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    artifact.ensure().await.expect("valid Linux archive");
    assert_eq!(
        std::fs::read(directory.join("livekit-server")).expect("installed"),
        FAKE_EXE
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(directory.join("livekit-server"))
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
}

#[cfg(unix)]
#[tokio::test]
async fn valid_existing_linux_artifact_restores_execute_bits_without_downloading() {
    use std::os::unix::fs::PermissionsExt;

    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::LinuxX86_64;
    let target = directory.join("livekit-server");
    std::fs::write(&target, FAKE_EXE).expect("existing artifact");
    let mut permissions = std::fs::metadata(&target).expect("metadata").permissions();
    permissions.set_mode(0o644);
    std::fs::set_permissions(&target, permissions).expect("non-executable artifact");
    let archive = fake_tar_gzip("livekit-server", FAKE_EXE);
    let (artifact, downloader) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    artifact.ensure().await.expect("executable artifact");
    assert_eq!(downloader.calls.load(Ordering::SeqCst), 0);
    let mode = std::fs::metadata(&target)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111);
}

#[tokio::test]
async fn forged_archive_and_executable_hashes_fail_closed() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::WindowsX86_64;
    let forged = vec![9, 9, 9];
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &forged, FAKE_EXE),
        Ok(vec![1, 2, 3]),
    );
    let reason = artifact.ensure().await.expect_err("forged archive");
    assert!(reason.contains("archive hash mismatch"));

    let archive = fake_zip("livekit-server.exe", &[4, 2]);
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    let reason = artifact.ensure().await.expect_err("forged executable");
    assert!(reason.contains("executable hash mismatch"));
}

#[tokio::test]
async fn corrupt_existing_artifact_triggers_exactly_one_redownload() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::WindowsX86_64;
    std::fs::write(directory.join("livekit-server.exe"), [0]).expect("corrupt artifact");
    let archive = fake_zip("livekit-server.exe", FAKE_EXE);
    let (artifact, downloader) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    artifact.ensure().await.expect("repaired artifact");
    assert_eq!(downloader.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read(directory.join("livekit-server.exe")).expect("repaired"),
        FAKE_EXE
    );
}

#[tokio::test]
async fn transport_and_archive_errors_degrade_without_throwing_or_installing() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::LinuxX86_64;
    let valid_archive = fake_tar_gzip("livekit-server", FAKE_EXE);
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &valid_archive, FAKE_EXE),
        Err("  offline\nwith details  ".to_owned()),
    );
    assert_eq!(
        artifact.ensure().await.expect_err("offline"),
        "offline with details"
    );

    let malformed_zip = vec![1, 3, 3, 7];
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &malformed_zip, FAKE_EXE),
        Ok(malformed_zip),
    );
    artifact.ensure().await.expect_err("bad archive");
    assert!(!directory.join("livekit-server").exists());
}

#[tokio::test]
async fn archive_must_contain_only_the_exact_expected_executable_name() {
    let directory = fixture_dir();
    let platform = LiveVoiceServerPlatform::LinuxX86_64;
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(FAKE_EXE.len() as u64);
    let name = b"../livekit-server";
    header.as_mut_bytes()[..name.len()].copy_from_slice(name);
    header.set_cksum();
    builder.append(&header, FAKE_EXE).expect("malicious entry");
    let archive = builder
        .into_inner()
        .expect("tar finish")
        .finish()
        .expect("gzip finish");
    let (artifact, _) = make_artifact(
        &directory,
        platform,
        pins(platform, &archive, FAKE_EXE),
        Ok(archive),
    );
    artifact.ensure().await.expect_err("wrong archive path");
    assert!(
        !directory
            .parent()
            .expect("parent")
            .join("livekit-server")
            .exists()
    );
    assert_eq!(
        LiveVoiceServerArchiveKind::TarGzip,
        platform.pins().archive_kind
    );
}
