use std::error::Error;
use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::NoConsoleWindow;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_000_000;
const MAX_STDERR_BYTES: usize = 64_000;
const MAX_STDIN_BYTES: usize = 256 * 1024;

/// Per-invocation options. A working directory is always required.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHelperOptions {
    pub cwd: PathBuf,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    pub input: Option<String>,
}

impl GitHelperOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            input: None,
        }
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn with_input(mut self, input: impl Into<String>) -> Self {
        self.input = Some(input.into());
        self
    }
}

/// Successful bounded git output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitResult {
    pub stdout: String,
    pub exit_code: i32,
    pub truncated: bool,
}

/// Structured failure metadata, including output needed by `git diff --no-index`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitError {
    message: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub truncated: bool,
    pub stderr: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl GitError {
    fn validation(message: &'static str, args: Vec<String>, cwd: &Path) -> Self {
        Self {
            message: message.to_owned(),
            exit_code: None,
            stdout: String::new(),
            truncated: false,
            stderr: String::new(),
            args,
            cwd: cwd.to_path_buf(),
        }
    }

    fn failed(
        args: &[String],
        cwd: &Path,
        exit_code: Option<i32>,
        stdout: &CapturedOutput,
        stderr: &CapturedOutput,
        detail: String,
    ) -> Self {
        let truncated = stdout.truncated;
        let stdout = String::from_utf8_lossy(&stdout.bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr.bytes).into_owned();
        let safe_detail = tail_text(&detail, 2_000);
        let exit_label = exit_code.map_or_else(String::new, |code| format!(" (exit {code})"));
        Self {
            message: format!("git {} failed{exit_label}: {safe_detail}", args.join(" ")),
            exit_code,
            stdout: tail_text(&stdout, 1_000_000),
            truncated,
            stderr: tail_text(&stderr, 2_000),
            args: args.to_vec(),
            cwd: cwd.to_path_buf(),
        }
    }
}

impl Display for GitError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for GitError {}

/// Run git with an argument array, no shell, tail-bounded output and a hard timeout.
pub async fn git<I, S>(args: I, options: &GitHelperOptions) -> Result<GitResult, Box<GitError>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect::<Vec<_>>();
    if options.timeout_ms == 0 {
        return Err(
            GitError::validation("git timeout must be positive.", args, &options.cwd).into(),
        );
    }
    if options.max_output_bytes == 0 {
        return Err(GitError::validation(
            "git output cap must be a positive integer.",
            args,
            &options.cwd,
        )
        .into());
    }
    if options
        .input
        .as_ref()
        .is_some_and(|input| input.len() > MAX_STDIN_BYTES)
    {
        return Err(GitError::validation(
            "git input exceeds the 256 KB safety limit.",
            args,
            &options.cwd,
        )
        .into());
    }

    let mut command = Command::new("git").no_console_window();
    command
        .args(&args)
        .current_dir(&options.cwd)
        .env_clear()
        .envs(crate::sanitized_child_environment(std::env::vars()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(GitError::failed(
                &args,
                &options.cwd,
                None,
                &CapturedOutput::default(),
                &CapturedOutput::default(),
                error.to_string(),
            )
            .into());
        }
    };

    let mut stdin = child.stdin.take().expect("piped git stdin must exist");
    let stdout = child.stdout.take().expect("piped git stdout must exist");
    let stderr = child.stderr.take().expect("piped git stderr must exist");
    let input = options.input.clone().unwrap_or_default();
    let stdin_task = tokio::spawn(async move {
        // stdin failures are reported by the process exit/stderr, as in Node.
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let stdout_task = tokio::spawn(read_bounded(stdout, options.max_output_bytes));
    let stderr_task = tokio::spawn(read_bounded(
        stderr,
        options.max_output_bytes.min(MAX_STDERR_BYTES),
    ));

    let (timed_out, status, wait_error) =
        match tokio::time::timeout(Duration::from_millis(options.timeout_ms), child.wait()).await {
            Ok(Ok(status)) => (false, Some(status), None),
            Ok(Err(error)) => (false, None, Some(error.to_string())),
            Err(_) => {
                // `kill` also waits for direct-child reaping, avoiding zombies.
                let _ = child.kill().await;
                (true, None, None)
            }
        };

    stdin_task.abort();
    let _ = stdin_task.await;
    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    let exit_code = status.and_then(|status| status.code());

    if !timed_out && exit_code == Some(0) {
        return Ok(GitResult {
            stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
            exit_code: 0,
            truncated: stdout.truncated,
        });
    }

    let stderr_text = String::from_utf8_lossy(&stderr.bytes).into_owned();
    let detail = if timed_out {
        format!("timed out after {}ms", options.timeout_ms)
    } else if let Some(error) = wait_error {
        error
    } else if !stderr_text.is_empty() {
        stderr_text
    } else {
        format!(
            "exited with code {}",
            exit_code.map_or_else(|| "unknown".to_owned(), |code| code.to_string())
        )
    };
    Err(GitError::failed(&args, &options.cwd, exit_code, &stdout, &stderr, detail).into())
}

#[derive(Default)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

async fn read_bounded(mut reader: impl AsyncRead + Unpin, max_bytes: usize) -> CapturedOutput {
    let mut captured = CapturedOutput::default();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return captured,
            Ok(read) => append_tail(&mut captured, &chunk[..read], max_bytes),
        }
    }
}

fn append_tail(captured: &mut CapturedOutput, chunk: &[u8], max_bytes: usize) {
    if captured.bytes.len() + chunk.len() > max_bytes {
        captured.truncated = true;
    }
    if chunk.len() >= max_bytes {
        captured.bytes.clear();
        captured
            .bytes
            .extend_from_slice(&chunk[chunk.len() - max_bytes..]);
        return;
    }
    let allowed = max_bytes - chunk.len();
    if captured.bytes.len() > allowed {
        captured.bytes.drain(..captured.bytes.len() - allowed);
    }
    captured.bytes.extend_from_slice(chunk);
}

fn tail_text(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let count = chars.clone().count();
    if count <= max_chars {
        return value.to_owned();
    }
    chars.nth(count - max_chars - 1);
    chars.collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::{CapturedOutput, GitHelperOptions, append_tail, git, tail_text};

    async fn init(path: &Path) {
        git(["init"], &GitHelperOptions::new(path))
            .await
            .expect("git init");
    }

    #[tokio::test]
    async fn uses_argument_array_in_unicode_cwd_and_retains_output_tail() {
        let parent = TempDir::new().expect("tempdir");
        let directory = parent.path().join("空 白 repo");
        tokio::fs::create_dir(&directory).await.expect("repo dir");
        init(&directory).await;

        let result = git(
            ["rev-parse", "--is-inside-work-tree"],
            &GitHelperOptions::new(&directory),
        )
        .await
        .expect("rev-parse");
        assert_eq!(result.stdout.trim(), "true");
        assert_eq!(result.exit_code, 0);
        assert!(!result.truncated);

        tokio::fs::write(
            directory.join("large.txt"),
            format!("{}TAIL\n", "a".repeat(4_096)),
        )
        .await
        .expect("large file");
        git(["add", "large.txt"], &GitHelperOptions::new(&directory))
            .await
            .expect("git add");
        let capped = git(
            ["show", ":large.txt"],
            &GitHelperOptions::new(&directory).with_max_output_bytes(128),
        )
        .await
        .expect("git show");
        assert!(capped.stdout.len() <= 128);
        assert!(capped.stdout.contains("TAIL"));
        assert!(capped.truncated);
    }

    #[tokio::test]
    async fn surfaces_structured_error_metadata() {
        let directory = TempDir::new().expect("tempdir");
        let error = git(["status"], &GitHelperOptions::new(directory.path()))
            .await
            .expect_err("status outside a repository must fail");
        assert!(error.to_string().contains("failed"));
        assert!(error.exit_code.is_some());
        assert_eq!(error.args, ["status"]);
        assert_eq!(error.cwd, directory.path());
        assert!(!error.stderr.is_empty());
    }

    #[tokio::test]
    async fn reports_spawn_errors_without_an_exit_code() {
        let directory = TempDir::new().expect("tempdir");
        let missing = directory.path().join("missing");
        let error = git(["status"], &GitHelperOptions::new(&missing))
            .await
            .expect_err("missing cwd must fail");
        assert_eq!(error.exit_code, None);
        assert_eq!(error.cwd, missing);
    }

    #[tokio::test]
    async fn kills_an_invocation_that_exceeds_its_timeout() {
        let directory = TempDir::new().expect("tempdir");
        init(directory.path()).await;
        let error = git(
            [
                "-c",
                "alias.coterm-wait=!node -e \"setTimeout(()=>{},2000)\"",
                "coterm-wait",
            ],
            &GitHelperOptions::new(directory.path()).with_timeout_ms(50),
        )
        .await
        .expect_err("slow git alias must time out");
        assert!(error.to_string().contains("timed out after 50ms"));
    }

    #[tokio::test]
    async fn accepts_bounded_stdin_and_rejects_oversized_input() {
        let directory = TempDir::new().expect("tempdir");
        let result = git(
            ["hash-object", "--stdin"],
            &GitHelperOptions::new(directory.path()).with_input("hello\n"),
        )
        .await
        .expect("stdin");
        assert_eq!(
            result.stdout.trim(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );

        let error = git(
            ["hash-object", "--stdin"],
            &GitHelperOptions::new(directory.path()).with_input("x".repeat(256 * 1024 + 1)),
        )
        .await
        .expect_err("oversized input must fail");
        assert_eq!(
            error.to_string(),
            "git input exceeds the 256 KB safety limit."
        );
    }

    #[tokio::test]
    async fn validates_timeout_and_output_cap_before_spawning() {
        let directory = TempDir::new().expect("tempdir");
        let timeout = git(
            ["status"],
            &GitHelperOptions::new(directory.path()).with_timeout_ms(0),
        )
        .await
        .expect_err("zero timeout must fail");
        assert_eq!(timeout.to_string(), "git timeout must be positive.");

        let cap = git(
            ["status"],
            &GitHelperOptions::new(directory.path()).with_max_output_bytes(0),
        )
        .await
        .expect_err("zero output cap must fail");
        assert_eq!(
            cap.to_string(),
            "git output cap must be a positive integer."
        );
    }

    #[test]
    fn bounded_buffers_and_error_text_keep_the_tail() {
        let mut output = CapturedOutput::default();
        append_tail(&mut output, b"abcd", 4);
        append_tail(&mut output, b"ef", 4);
        assert_eq!(output.bytes, b"cdef");
        assert!(output.truncated);
        append_tail(&mut output, b"12345", 4);
        assert_eq!(output.bytes, b"2345");
        assert_eq!(tail_text("ab字cd", 3), "字cd");
    }
}
