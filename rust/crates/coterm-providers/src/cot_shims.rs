//! Generated `cot` command-line launchers for cross-pane agent mail.
//!
//! The Windows PowerShell implementation and thin `cmd`/Git Bash forwarders
//! match Electron. Linux uses the same pane bearer contract through a native
//! bash entrypoint; no Node sidecar or persistent Python helper is required.

use std::{fs, io, path::PathBuf};

/// All generated scripts, kept separately so byte-level parity tests can cover
/// the Windows Git Bash forwarder while Linux installs the POSIX implementation.
pub struct CotScripts {
    pub ps1: String,
    pub cmd: String,
    pub bash: String,
    pub posix: String,
}

/// Render the PowerShell mail implementation and platform-specific forwarders.
/// Failures always use exit code 2 so an agent can branch without parsing text.
pub fn render_cot_scripts() -> CotScripts {
    let ps1 = POWERSHELL_LINES.join("\r\n") + "\r\n";
    let cmd = CMD_LINES.join("\r\n") + "\r\n";
    let bash = GIT_BASH_LINES.join("\n") + "\n";
    let posix = POSIX_LINES.join("\n") + "\n";
    CotScripts {
        ps1,
        cmd,
        bash,
        posix,
    }
}

/// Regenerate all three launchers in the channel-owned user-data directory.
/// PowerShell 5.1 requires a BOM for reliable non-ASCII diagnostics. The POSIX
/// entrypoint is executable; Windows keeps the original Git Bash forwarder.
pub fn ensure_cot_shims(user_data_path: &std::path::Path) -> io::Result<PathBuf> {
    let dir = user_data_path.join("agent-launchers");
    fs::create_dir_all(&dir)?;
    let scripts = render_cot_scripts();
    let mut ps1 = vec![0xef, 0xbb, 0xbf];
    ps1.extend_from_slice(scripts.ps1.as_bytes());
    fs::write(dir.join("cot.ps1"), ps1)?;
    fs::write(dir.join("cot.cmd"), scripts.cmd)?;
    let entrypoint = if cfg!(windows) {
        scripts.bash
    } else {
        scripts.posix
    };
    let target = dir.join("cot");
    fs::write(&target, entrypoint)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    }
    Ok(dir)
}

/// Put generated launchers first in a child PATH without mutating process-wide
/// environment. Existing entries retain their order. Comparison follows the
/// host filesystem convention (case-insensitive on Windows).
pub fn prepend_launcher_dir(
    launcher_dir: &std::path::Path,
    inherited: Option<&str>,
) -> io::Result<String> {
    use std::ffi::OsString;
    let inherited = std::env::split_paths(&inherited.map_or_else(OsString::new, OsString::from))
        .collect::<Vec<_>>();
    if inherited.iter().any(|entry| {
        if cfg!(windows) {
            entry
                .to_string_lossy()
                .eq_ignore_ascii_case(&launcher_dir.to_string_lossy())
        } else {
            entry == launcher_dir
        }
    }) {
        return Ok(std::env::join_paths(inherited)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
            .to_string_lossy()
            .into_owned());
    }
    let paths = std::iter::once(launcher_dir.to_path_buf()).chain(inherited);
    Ok(std::env::join_paths(paths)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
        .to_string_lossy()
        .into_owned())
}

const POWERSHELL_LINES: &[&str] = &[
    "# cot - Coterm cross-pane agent mail (@-mentions).",
    "# Regenerated on every app start by ensureAgentShims; do not hand-edit.",
    "# usage: cot @handle [--wait [--timeout SEC]] <message> | cot read @handle | cot name <pane|terminalId> <handle> | cot who",
    "$ErrorActionPreference = 'Stop'",
    "",
    "function Cot-Fail([string]$Message) {",
    "  [Console]::Out.WriteLine($Message)",
    "  exit 2",
    "}",
    "",
    "if (-not $env:COTERM_MAIL_URL -or -not $env:COTERM_MAIL_TOKEN) {",
    "  Cot-Fail 'cot: no Coterm mail identity in this shell (COTERM_MAIL_URL / COTERM_MAIL_TOKEN unset)'",
    "}",
    "",
    "$MailHeaders = @{",
    "  Authorization = ('Bearer ' + $env:COTERM_MAIL_TOKEN)",
    "  Accept = 'text/plain'",
    "}",
    "",
    "function Cot-Post([string]$Route, [string]$JsonBody, [int]$RequestTimeoutSec = 10) {",
    "  try {",
    "    $Bytes = [System.Text.Encoding]::UTF8.GetBytes($JsonBody)",
    "    return Invoke-RestMethod -Method Post -Uri ($env:COTERM_MAIL_URL + $Route) -Headers $MailHeaders -ContentType 'application/json; charset=utf-8' -Body $Bytes -TimeoutSec $RequestTimeoutSec",
    "  } catch {",
    "    $Response = $_.Exception.Response",
    "    if ($Response) {",
    "      try {",
    "        $Reader = New-Object System.IO.StreamReader($Response.GetResponseStream(), [System.Text.Encoding]::UTF8)",
    "        $ServerMessage = $Reader.ReadToEnd().Trim()",
    "        $Reader.Dispose()",
    "        if ($ServerMessage) { Cot-Fail $ServerMessage }",
    "      } catch { }",
    "    }",
    "    Cot-Fail ('cot: request failed: ' + $_.Exception.Message)",
    "  }",
    "}",
    "",
    "$Usage = 'usage: cot @handle [--wait [--timeout SEC]] <message> | cot read @handle | cot name <pane|terminalId> <handle> | cot who'",
    "if (-not $args -or $args.Count -eq 0) { Cot-Fail $Usage }",
    "",
    "if ($args[0] -eq 'who') {",
    "  $Out = Cot-Post '/who' '{}'",
    "  [Console]::Out.WriteLine($Out)",
    "  exit 0",
    "}",
    "if ($args[0] -eq 'read') {",
    "  if ($args.Count -ne 2) { Cot-Fail 'usage: cot read @handle' }",
    "  $Payload = @{ to = [string]$args[1] } | ConvertTo-Json -Compress",
    "  $Out = Cot-Post '/read' $Payload",
    "  [Console]::Out.WriteLine($Out)",
    "  exit 0",
    "}",
    "if ($args[0] -eq 'name') {",
    "  if ($args.Count -ne 3) { Cot-Fail 'usage: cot name <pane|terminalId> <handle>' }",
    "  $Payload = @{ target = [string]$args[1]; handle = [string]$args[2] } | ConvertTo-Json -Compress",
    "  $Out = Cot-Post '/name' $Payload",
    "  [Console]::Out.WriteLine($Out)",
    "  exit 0",
    "}",
    "",
    "$To = [string]$args[0]",
    "if (-not $To.StartsWith('@')) { Cot-Fail $Usage }",
    "$Wait = $false",
    "$TimeoutSec = 120",
    "$MessageParts = @()",
    "for ($Index = 1; $Index -lt $args.Count; $Index++) {",
    "  if ($args[$Index] -eq '--wait') { $Wait = $true; continue }",
    "  if ($args[$Index] -eq '--timeout') {",
    "    if ($Index + 1 -ge $args.Count) { Cot-Fail 'cot: --timeout requires seconds (1-300)' }",
    "    $Index++",
    "    if (-not [int]::TryParse([string]$args[$Index], [ref]$TimeoutSec) -or $TimeoutSec -lt 1 -or $TimeoutSec -gt 300) { Cot-Fail 'cot: --timeout requires seconds (1-300)' }",
    "    $Wait = $true",
    "    continue",
    "  }",
    "  $MessageParts += [string]$args[$Index]",
    "}",
    "$Message = ($MessageParts -join ' ').Trim()",
    "if (-not $Message) { Cot-Fail 'cot: empty message' }",
    "$Fields = @{ to = $To; text = $Message }",
    "if ($Wait) { $Fields.timeoutSec = $TimeoutSec }",
    "$Payload = $Fields | ConvertTo-Json -Compress",
    "if ($Wait) {",
    "  $Out = Cot-Post '/wait' $Payload ($TimeoutSec + 10)",
    "} else {",
    "  $Out = Cot-Post '/send' $Payload",
    "}",
    "[Console]::Out.WriteLine($Out)",
    "exit 0",
];

const CMD_LINES: &[&str] = &[
    "@echo off",
    "rem cot - Coterm agent mail CLI. Regenerated at app start; do not edit.",
    "powershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0cot.ps1\" %*",
    "exit /b %ERRORLEVEL%",
];

const GIT_BASH_LINES: &[&str] = &[
    "#!/usr/bin/env bash",
    "# cot - Coterm agent mail CLI (Git Bash): forward to the single .ps1 impl.",
    "# pwsh resolves cot.ps1 natively and handles non-ASCII args most reliably;",
    "# cmd/Git Bash wrappers can mangle CJK on the way through.",
    "set -euo pipefail",
    "dir=\"$(cd \"$(dirname \"${BASH_SOURCE[0]}\")\" && pwd)\"",
    "ps1=\"$(cygpath -w \"$dir/cot.ps1\")\"",
    "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"$ps1\" \"$@\"",
];

const POSIX_LINES: &[&str] = &[
    "#!/usr/bin/env bash",
    "# cot - Coterm agent mail CLI for Linux. Regenerated at app start.",
    "set -uo pipefail",
    "shopt -s extglob",
    "",
    "cot_fail() {",
    "  printf '%s\\n' \"$1\"",
    "  exit 2",
    "}",
    "",
    "if [[ -z \"${COTERM_MAIL_URL:-}\" || -z \"${COTERM_MAIL_TOKEN:-}\" ]]; then",
    "  cot_fail 'cot: no Coterm mail identity in this shell (COTERM_MAIL_URL / COTERM_MAIL_TOKEN unset)'",
    "fi",
    "command -v curl >/dev/null 2>&1 || cot_fail 'cot: curl is required'",
    "",
    "json_escape() {",
    "  local value=$1 char escaped='' code escaped_char i",
    "  for ((i = 0; i < ${#value}; i++)); do",
    "    char=${value:i:1}",
    "    case $char in",
    "      '\"') escaped+='\\\"' ;;",
    "      \\\\) escaped+='\\\\' ;;",
    "      $'\\b') escaped+='\\b' ;;",
    "      $'\\f') escaped+='\\f' ;;",
    "      $'\\n') escaped+='\\n' ;;",
    "      $'\\r') escaped+='\\r' ;;",
    "      $'\\t') escaped+='\\t' ;;",
    "      *)",
    "        printf -v code '%d' \"'$char\"",
    "        if ((code < 32)); then",
    "          printf -v escaped_char '\\\\u%04x' \"$code\"",
    "          escaped+=$escaped_char",
    "        else",
    "          escaped+=$char",
    "        fi",
    "        ;;",
    "    esac",
    "  done",
    "  JSON_ESCAPED=$escaped",
    "}",
    "",
    "cot_post() {",
    "  local route=$1 payload=$2 max_time=${3:-10} response status body",
    "  if ! response=$(curl --silent --show-error --noproxy '*' --max-time \"$max_time\" \\",
    "    --request POST --header \"Authorization: Bearer $COTERM_MAIL_TOKEN\" \\",
    "    --header 'Accept: text/plain' --header 'Content-Type: application/json; charset=utf-8' \\",
    "    --data-binary \"$payload\" --write-out $'\\n%{http_code}' \\",
    "    \"${COTERM_MAIL_URL}${route}\" 2>&1); then",
    "    cot_fail \"cot: request failed: $response\"",
    "  fi",
    "  status=${response##*$'\\n'}",
    "  body=${response%$'\\n'*}",
    "  while [[ $body == *$'\\n' || $body == *$'\\r' ]]; do body=${body%?}; done",
    "  if [[ $status != 2[0-9][0-9] ]]; then",
    "    if [[ -n $body ]]; then",
    "      cot_fail \"$body\"",
    "    fi",
    "    cot_fail \"cot: request failed: HTTP $status\"",
    "  fi",
    "  printf '%s\\n' \"$body\"",
    "}",
    "",
    "usage='usage: cot @handle [--wait [--timeout SEC]] <message> | cot read @handle | cot name <pane|terminalId> <handle> | cot who'",
    "if (($# == 0)); then",
    "  cot_fail \"$usage\"",
    "fi",
    "if [[ $1 == 'who' ]]; then",
    "  cot_post '/who' '{}'",
    "  exit 0",
    "fi",
    "if [[ $1 == 'read' ]]; then",
    "  (($# == 2)) || cot_fail 'usage: cot read @handle'",
    "  json_escape \"$2\"",
    "  cot_post '/read' \"{\\\"to\\\":\\\"${JSON_ESCAPED}\\\"}\"",
    "  exit 0",
    "fi",
    "if [[ $1 == 'name' ]]; then",
    "  (($# == 3)) || cot_fail 'usage: cot name <pane|terminalId> <handle>'",
    "  json_escape \"$2\"",
    "  target=$JSON_ESCAPED",
    "  json_escape \"$3\"",
    "  cot_post '/name' \"{\\\"target\\\":\\\"${target}\\\",\\\"handle\\\":\\\"${JSON_ESCAPED}\\\"}\"",
    "  exit 0",
    "fi",
    "to=$1",
    "[[ $to == @* ]] || cot_fail \"$usage\"",
    "shift",
    "wait_for_idle=0",
    "timeout=120",
    "message_parts=()",
    "while (($#)); do",
    "  case $1 in",
    "    --wait) wait_for_idle=1; shift ;;",
    "    --timeout)",
    "      (($# >= 2)) || cot_fail 'cot: --timeout requires seconds (1-300)'",
    "      [[ $2 =~ ^[0-9]+$ ]] || cot_fail 'cot: --timeout requires seconds (1-300)'",
    "      timeout=$2",
    "      ((timeout >= 1 && timeout <= 300)) || cot_fail 'cot: --timeout requires seconds (1-300)'",
    "      wait_for_idle=1",
    "      shift 2",
    "      ;;",
    "    *) message_parts+=(\"$1\"); shift ;;",
    "  esac",
    "done",
    "message=${message_parts[*]:-}",
    "message=${message##+([[:space:]])}",
    "message=${message%%+([[:space:]])}",
    "[[ -n $message ]] || cot_fail 'cot: empty message'",
    "json_escape \"$to\"",
    "escaped_to=$JSON_ESCAPED",
    "json_escape \"$message\"",
    "payload=\"{\\\"to\\\":\\\"${escaped_to}\\\",\\\"text\\\":\\\"${JSON_ESCAPED}\\\"}\"",
    "if ((wait_for_idle)); then",
    "  payload=\"{\\\"to\\\":\\\"${escaped_to}\\\",\\\"text\\\":\\\"${JSON_ESCAPED}\\\",\\\"timeoutSec\\\":${timeout}}\"",
    "  cot_post '/wait' \"$payload\" \"$((timeout + 10))\"",
    "else",
    "  cot_post '/send' \"$payload\"",
    "fi",
    "exit 0",
];

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::{ensure_cot_shims, prepend_launcher_dir, render_cot_scripts};

    #[test]
    fn cot_shims_powershell_and_windows_forwarders_match_the_mail_contract() {
        let scripts = render_cot_scripts();
        for needle in [
            "function Cot-Fail",
            "exit 2",
            "$env:COTERM_MAIL_URL",
            "$env:COTERM_MAIL_TOKEN",
            "Authorization = ('Bearer ' + $env:COTERM_MAIL_TOKEN)",
            "Accept = 'text/plain'",
            "Invoke-RestMethod -Method Post",
            "'/send'",
            "'/who'",
            "'/read'",
            "'/name'",
            "'/wait'",
            "--wait",
            "--timeout",
        ] {
            assert!(scripts.ps1.contains(needle), "missing {needle:?}");
        }
        assert!(scripts.ps1.ends_with("\r\n"));
        assert!(scripts.cmd.contains("cot.ps1"));
        assert!(scripts.cmd.contains("exit /b %ERRORLEVEL%"));
        assert!(scripts.cmd.ends_with("\r\n"));
    }

    #[test]
    fn cot_shims_posix_entrypoint_is_lf_only_and_never_forwards_to_windows() {
        let scripts = render_cot_scripts();
        for bash in [&scripts.bash, &scripts.posix] {
            assert!(bash.starts_with("#!/usr/bin/env bash"));
            assert!(!bash.contains('\r'));
        }
        assert!(scripts.posix.contains("COTERM_MAIL_URL"));
        assert!(scripts.posix.contains("COTERM_MAIL_TOKEN"));
        assert!(scripts.posix.contains("exit 2"));
        assert!(scripts.bash.contains("cygpath"));
        assert!(scripts.bash.contains("powershell.exe"));
        assert!(!scripts.posix.contains("cygpath"));
        assert!(!scripts.posix.contains("powershell.exe"));
        assert!(scripts.posix.contains("curl"));
        assert!(scripts.posix.contains("--noproxy"));
    }

    #[test]
    fn cot_shims_writes_bom_and_executable_entrypoint_idempotently() {
        let temp = tempfile::tempdir().unwrap();
        let dir = ensure_cot_shims(temp.path()).unwrap();
        let ps1 = fs::read(dir.join("cot.ps1")).unwrap();
        assert!(ps1.starts_with(&[0xef, 0xbb, 0xbf]));
        assert!(
            fs::read_to_string(dir.join("cot.cmd"))
                .unwrap()
                .contains("powershell -NoProfile -ExecutionPolicy Bypass")
        );
        assert!(
            fs::read_to_string(dir.join("cot"))
                .unwrap()
                .starts_with("#!/usr/bin/env bash")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(
                fs::metadata(dir.join("cot")).unwrap().permissions().mode() & 0o111,
                0
            );
        }
        let before = fs::read(dir.join("cot")).unwrap();
        assert_eq!(ensure_cot_shims(temp.path()).unwrap(), dir);
        assert_eq!(fs::read(dir.join("cot")).unwrap(), before);
    }

    #[test]
    fn cot_shims_path_prepend_is_deduplicated_without_dropping_existing_entries() {
        let dir = Path::new(if cfg!(windows) {
            r"C:\Coterm\agent-launchers"
        } else {
            "/tmp/Coterm/agent-launchers"
        });
        let separator = if cfg!(windows) { ";" } else { ":" };
        let inherited = if cfg!(windows) {
            r"C:\Windows\System32;C:\Tools"
        } else {
            "/usr/local/bin:/usr/bin"
        };
        let path = prepend_launcher_dir(dir, Some(inherited)).unwrap();
        assert!(path.starts_with(&dir.to_string_lossy().to_string()));
        assert!(path.contains(separator));
        assert!(path.ends_with(if cfg!(windows) {
            r"C:\Tools"
        } else {
            "/usr/bin"
        }));
        assert_eq!(
            prepend_launcher_dir(dir, Some(&path)).unwrap(),
            path,
            "an existing launcher directory must not be duplicated"
        );
    }
}
