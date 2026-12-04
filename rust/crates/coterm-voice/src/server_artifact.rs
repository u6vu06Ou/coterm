//! Pinned LiveKit server artifact acquisition.
//!
//! Only the host chooses the artifact directory and release pins. Downloads are
//! size-bounded and both the archive and the single named executable are hashed
//! before a sibling temporary file replaces any corrupt existing artifact.

use std::fmt;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::duplex_service::LiveVoiceArtifactPort;

pub const LIVEKIT_SERVER_VERSION: &str = "1.13.5";
pub const LIVEKIT_SERVER_WINDOWS_ZIP_URL: &str =
    "https://github.com/livekit/livekit/releases/download/v1.13.5/livekit_1.13.5_windows_amd64.zip";
pub const LIVEKIT_SERVER_WINDOWS_ZIP_SHA256: &str =
    "3ec7eaa76ef64063bf21f78364733703e0969612cb92ffd60661ed45fa4a8906";
pub const LIVEKIT_SERVER_WINDOWS_EXE_SHA256: &str =
    "0caf64f2ca235af462c9bcbaa2670c7420a4229753bb067eabb6b93557701ca1";
pub const LIVEKIT_SERVER_LINUX_ARCHIVE_URL: &str = "https://github.com/livekit/livekit/releases/download/v1.13.5/livekit_1.13.5_linux_amd64.tar.gz";
pub const LIVEKIT_SERVER_LINUX_ARCHIVE_SHA256: &str =
    "c020fac437b7cc9b776eef1ad5ea8af77be9acfa07602eca20a3a44930dfbc70";
pub const LIVEKIT_SERVER_LINUX_EXE_SHA256: &str =
    "51a1bbe04439b33d6d7a6d6d83fdefad9b938162c341f0f07f75af03e456b49a";

const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
const MAX_EXECUTABLE_BYTES: usize = 128 * 1024 * 1024;
const MAX_REASON_UTF16: usize = 240;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveVoiceServerPlatform {
    LinuxX86_64,
    WindowsX86_64,
}

impl LiveVoiceServerPlatform {
    pub fn current() -> Option<Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return Some(Self::LinuxX86_64);
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        return Some(Self::WindowsX86_64);
        #[allow(unreachable_code)]
        None
    }

    pub fn pins(self) -> LiveVoiceServerArtifactPins {
        match self {
            Self::LinuxX86_64 => LiveVoiceServerArtifactPins {
                archive_url: LIVEKIT_SERVER_LINUX_ARCHIVE_URL.to_owned(),
                archive_sha256: LIVEKIT_SERVER_LINUX_ARCHIVE_SHA256.to_owned(),
                executable_sha256: LIVEKIT_SERVER_LINUX_EXE_SHA256.to_owned(),
                executable_name: "livekit-server".to_owned(),
                archive_kind: LiveVoiceServerArchiveKind::TarGzip,
            },
            Self::WindowsX86_64 => LiveVoiceServerArtifactPins {
                archive_url: LIVEKIT_SERVER_WINDOWS_ZIP_URL.to_owned(),
                archive_sha256: LIVEKIT_SERVER_WINDOWS_ZIP_SHA256.to_owned(),
                executable_sha256: LIVEKIT_SERVER_WINDOWS_EXE_SHA256.to_owned(),
                executable_name: "livekit-server.exe".to_owned(),
                archive_kind: LiveVoiceServerArchiveKind::Zip,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveVoiceServerArchiveKind {
    Zip,
    TarGzip,
}

#[derive(Clone)]
pub struct LiveVoiceServerArtifactPins {
    pub archive_url: String,
    pub archive_sha256: String,
    pub executable_sha256: String,
    pub executable_name: String,
    pub archive_kind: LiveVoiceServerArchiveKind,
}

impl fmt::Debug for LiveVoiceServerArtifactPins {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveVoiceServerArtifactPins")
            .field("archive_url", &self.archive_url)
            .field("archive_sha256", &self.archive_sha256)
            .field("executable_sha256", &self.executable_sha256)
            .field("executable_name", &self.executable_name)
            .field("archive_kind", &self.archive_kind)
            .finish()
    }
}

#[async_trait]
pub trait LiveVoiceServerArchiveDownload: Send + Sync {
    async fn download(&self, url: &str) -> Result<Vec<u8>, String>;
}

pub struct ReqwestLiveVoiceServerArchiveDownload {
    client: reqwest::Client,
}

impl ReqwestLiveVoiceServerArchiveDownload {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::limited(5))
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|_| "LiveKit server download client is unavailable.".to_owned())?;
        Ok(Self { client })
    }
}

#[async_trait]
impl LiveVoiceServerArchiveDownload for ReqwestLiveVoiceServerArchiveDownload {
    async fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| "LiveKit server download failed.".to_owned())?;
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "LiveKit server download failed.".to_owned())?;
            if bytes.len().saturating_add(chunk.len()) > MAX_ARCHIVE_BYTES {
                return Err("LiveKit server archive is too large.".to_owned());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

pub struct LiveVoiceServerArtifact {
    target_dir: PathBuf,
    platform: Option<LiveVoiceServerPlatform>,
    pins: Option<LiveVoiceServerArtifactPins>,
    downloader: Option<Arc<dyn LiveVoiceServerArchiveDownload>>,
}

impl LiveVoiceServerArtifact {
    pub fn new(target_dir: impl Into<PathBuf>) -> Self {
        Self {
            target_dir: target_dir.into(),
            platform: LiveVoiceServerPlatform::current(),
            pins: None,
            downloader: None,
        }
    }

    /// Dependency injection mirrors the original unit-test boundary. Production
    /// callers use `new`, retaining the compiled-in release URL and both hashes.
    pub fn with_dependencies(
        target_dir: impl Into<PathBuf>,
        platform: LiveVoiceServerPlatform,
        pins: LiveVoiceServerArtifactPins,
        downloader: Arc<dyn LiveVoiceServerArchiveDownload>,
    ) -> Self {
        Self {
            target_dir: target_dir.into(),
            platform: Some(platform),
            pins: Some(pins),
            downloader: Some(downloader),
        }
    }

    pub async fn ensure(&self) -> Result<PathBuf, String> {
        let platform = self
            .platform
            .ok_or_else(|| "LiveKit server artifact is unsupported on this platform.".to_owned())?;
        let pins = self.pins.clone().unwrap_or_else(|| platform.pins());
        let target = self.target_dir.join(&pins.executable_name);
        if read_verified(&target, &pins.executable_sha256)
            .await
            .is_ok()
        {
            return Ok(target);
        }
        let downloader = match &self.downloader {
            Some(downloader) => Arc::clone(downloader),
            None => Arc::new(ReqwestLiveVoiceServerArchiveDownload::new()?),
        };
        let archive = downloader
            .download(&pins.archive_url)
            .await
            .map_err(bounded_reason)?;
        if sha256_hex(&archive) != pins.archive_sha256 {
            return Err("LiveKit server archive hash mismatch.".to_owned());
        }
        let kind = pins.archive_kind;
        let name = pins.executable_name.clone();
        let executable =
            tokio::task::spawn_blocking(move || extract_executable(&archive, kind, &name))
                .await
                .map_err(|_| "LiveKit server archive verification stopped.".to_owned())??;
        if sha256_hex(&executable) != pins.executable_sha256 {
            return Err("LiveKit server executable hash mismatch.".to_owned());
        }
        write_executable(&self.target_dir, &target, &executable).await?;
        read_verified(&target, &pins.executable_sha256).await?;
        Ok(target)
    }
}

#[async_trait]
impl LiveVoiceArtifactPort for LiveVoiceServerArtifact {
    async fn ensure_livekit_server(&self) -> Result<PathBuf, String> {
        self.ensure().await
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn read_verified(target: &Path, expected_sha256: &str) -> Result<PathBuf, String> {
    let metadata = tokio::fs::metadata(target)
        .await
        .map_err(|_| "LiveKit server artifact is missing.".to_owned())?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err("LiveKit server artifact is empty.".to_owned());
    }
    if metadata.len() > MAX_EXECUTABLE_BYTES as u64 {
        return Err("LiveKit server artifact is too large.".to_owned());
    }
    let bytes = tokio::fs::read(target).await.map_err(bounded_reason)?;
    if sha256_hex(&bytes) != expected_sha256 {
        return Err("LiveKit server artifact hash mismatch.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o111 == 0 {
            let mut permissions = metadata.permissions();
            permissions.set_mode(mode | 0o111);
            tokio::fs::set_permissions(target, permissions)
                .await
                .map_err(bounded_reason)?;
        }
    }
    Ok(target.to_path_buf())
}

fn extract_executable(
    archive: &[u8],
    kind: LiveVoiceServerArchiveKind,
    executable_name: &str,
) -> Result<Vec<u8>, String> {
    match kind {
        LiveVoiceServerArchiveKind::Zip => {
            let mut zip = zip::ZipArchive::new(Cursor::new(archive)).map_err(bounded_reason)?;
            let mut entry = zip
                .by_name(executable_name)
                .map_err(|_| "LiveKit server executable not found in archive.".to_owned())?;
            read_bounded(&mut entry)
        }
        LiveVoiceServerArchiveKind::TarGzip => {
            let decoder = GzDecoder::new(Cursor::new(archive));
            let mut tar = tar::Archive::new(decoder);
            let entries = tar.entries().map_err(bounded_reason)?;
            for entry in entries {
                let mut entry = entry.map_err(bounded_reason)?;
                if entry.path().map_err(bounded_reason)? == Path::new(executable_name) {
                    return read_bounded(&mut entry);
                }
            }
            Err("LiveKit server executable not found in archive.".to_owned())
        }
    }
}

fn read_bounded(reader: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take((MAX_EXECUTABLE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(bounded_reason)?;
    if bytes.len() > MAX_EXECUTABLE_BYTES {
        return Err("LiveKit server executable is too large.".to_owned());
    }
    Ok(bytes)
}

async fn write_executable(target_dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    tokio::fs::create_dir_all(target_dir)
        .await
        .map_err(bounded_reason)?;
    let temporary = target.with_extension(format!("download-{}", Uuid::new_v4().simple()));
    let write_result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o755);
        let mut file = options.open(&temporary).await.map_err(bounded_reason)?;
        file.write_all(bytes).await.map_err(bounded_reason)?;
        file.sync_all().await.map_err(bounded_reason)?;
        drop(file);
        #[cfg(windows)]
        if tokio::fs::try_exists(target).await.unwrap_or(false) {
            tokio::fs::remove_file(target)
                .await
                .map_err(bounded_reason)?;
        }
        tokio::fs::rename(&temporary, target)
            .await
            .map_err(bounded_reason)
    }
    .await;
    if write_result.is_err() {
        let _ = tokio::fs::remove_file(&temporary).await;
    }
    write_result
}

fn bounded_reason(error: impl fmt::Display) -> String {
    let normalized = error
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut units = 0;
    let mut end = 0;
    for (index, character) in normalized.char_indices() {
        if units + character.len_utf16() > MAX_REASON_UTF16 {
            break;
        }
        units += character.len_utf16();
        end = index + character.len_utf8();
    }
    normalized[..end].to_owned()
}
