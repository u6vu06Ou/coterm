use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
};

use crate::{
    DaemonConfig, DaemonError,
    daemon::{
        ADMIN_SECRET_FILE, ADMIN_SECRET_HEADER, DEFAULT_PORT, RUNTIME_FILE, RuntimeInfo,
        prepare_data_directory,
    },
    pairing::DeviceInfo,
    reverse_ssh::{
        DEFAULT_REVERSE_PORT, ReverseTunnelConfig, RunningReverseTunnel, validate_reverse_port,
    },
    ssh::is_valid_ssh_alias,
    start_daemon,
};
use coterm_security::redact_egress;
use serde_json::Value;
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputMode {
    Console,
    Windowless,
}

pub async fn console_main(arguments: Vec<String>) -> ExitCode {
    main_entry(arguments, OutputMode::Console).await
}

pub async fn windowless_main(arguments: Vec<String>) -> ExitCode {
    main_entry(arguments, OutputMode::Windowless).await
}

async fn main_entry(arguments: Vec<String>, output: OutputMode) -> ExitCode {
    let program = match output {
        OutputMode::Console => "coterm-headless",
        OutputMode::Windowless => "coterm-headlessw",
    };
    match run(arguments, output).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let error = redact_egress(&error.to_string());
            if output == OutputMode::Windowless {
                tracing::error!(target: "coterm::remote", "{error}");
            } else {
                eprintln!("{program}: {error}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(arguments: Vec<String>, output: OutputMode) -> Result<(), Box<dyn std::error::Error>> {
    let cli = parse_arguments_for(arguments, output)?;
    match cli.command {
        Command::Help => {
            print_help();
            Ok(())
        }
        Command::Serve => serve(cli, output).await,
        Command::Status => {
            let response = admin_request(&cli, "GET", "/__admin/status")?;
            require_status(response.0, 200)?;
            let body = response_body(response.1)?;
            println!("Daemon: running");
            println!("Daemon id: {}", string_field(&body, "daemonId")?);
            println!(
                "PID: {}",
                body.get("pid")
                    .and_then(Value::as_u64)
                    .ok_or("Admin response omitted pid")?
            );
            println!(
                "Port: {}",
                body.get("port")
                    .and_then(Value::as_u64)
                    .ok_or("Admin response omitted port")?
            );
            match body.get("reverseTunnel") {
                None | Some(Value::Null) => println!("Reverse tunnel: disabled"),
                Some(tunnel) if tunnel.is_object() => {
                    println!("Reverse tunnel: {}", string_field(tunnel, "phase")?);
                    println!(
                        "Remote port: {}",
                        tunnel
                            .get("remotePort")
                            .and_then(Value::as_u64)
                            .ok_or("Admin response omitted remotePort")?
                    );
                    if let Some(pid) = tunnel.get("pid").and_then(Value::as_u64) {
                        println!("Reverse SSH pid: {pid}");
                    }
                    if let Some(delay) = tunnel.get("retryInSeconds").and_then(Value::as_u64) {
                        println!("Retry in seconds: {delay}");
                    }
                    if let Some(error) = tunnel.get("lastError").and_then(Value::as_str) {
                        println!("Last tunnel error: {error}");
                    }
                }
                _ => return Err("Admin response has an invalid reverseTunnel".into()),
            }
            Ok(())
        }
        Command::Pair => {
            let response = admin_request(&cli, "POST", "/__admin/pair")?;
            require_status(response.0, 200)?;
            let body = response_body(response.1)?;
            println!("Pairing code: {}", string_field(&body, "code")?);
            println!(
                "Pairing expires at: {} (Unix seconds)",
                body.get("expiresAt")
                    .and_then(Value::as_i64)
                    .ok_or("Admin response omitted expiresAt")?
            );
            Ok(())
        }
        Command::DevicesList => {
            let response = admin_request(&cli, "GET", "/__admin/devices")?;
            require_status(response.0, 200)?;
            let body = response_body(response.1)?;
            let devices: Vec<DeviceInfo> = serde_json::from_value(body)?;
            if devices.is_empty() {
                println!("No paired devices.");
            }
            for device in devices {
                println!(
                    "{}\t{}\tcreated={}\tlastSeen={}",
                    device.id, device.name, device.created_at, device.last_seen
                );
            }
            Ok(())
        }
        Command::DevicesRevoke(ref device_id) => {
            if device_id.contains('/') || device_id.trim().is_empty() {
                return Err("Device id is invalid.".into());
            }
            let response = admin_request(&cli, "DELETE", &format!("/__admin/devices/{device_id}"))?;
            require_status(response.0, 204)?;
            println!("Device revoked: {device_id}");
            Ok(())
        }
        Command::Stop => {
            let response = admin_request(&cli, "POST", "/__admin/stop")?;
            require_status(response.0, 204)?;
            println!("Daemon stopped.");
            Ok(())
        }
    }
}

async fn serve(cli: Cli, output: OutputMode) -> Result<(), Box<dyn std::error::Error>> {
    if matches!(cli.command, Command::Help) {
        return Ok(());
    }
    prepare_data_directory(&cli.data_dir)?;
    init_logging(&cli.data_dir, output == OutputMode::Console)?;
    let port = cli.port.unwrap_or(DEFAULT_PORT);
    let reverse = cli
        .reverse_ssh
        .as_deref()
        .map(|alias| {
            ReverseTunnelConfig::new(
                alias.to_owned(),
                cli.reverse_port.unwrap_or(DEFAULT_REVERSE_PORT),
                port,
                None,
            )
        })
        .transpose()
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
    let daemon = start_daemon(DaemonConfig {
        port,
        data_dir: Some(cli.data_dir.clone()),
        ..DaemonConfig::default()
    })
    .await?;
    tracing::info!(target: "coterm::remote", port = daemon.address().port(), "Remote daemon started");
    let mut reverse_tunnel = reverse.map(|config| {
        let remote_port = config.remote_port;
        let tunnel = RunningReverseTunnel::start(config);
        daemon.set_reverse_tunnel_status(tunnel.status());
        tracing::info!(target: "coterm::remote", remote_port, "Reverse SSH supervisor started");
        tunnel
    });
    if output == OutputMode::Console {
        println!("Headless terminal daemon: http://{}", daemon.address());
        println!("Daemon id: {}", daemon.daemon_id());
        println!("Pairing code: {}", daemon.pairing_offer().code);
        println!(
            "Pairing expires at: {} (Unix seconds; 120-second lifetime)",
            daemon.pairing_offer().expires_at
        );
    }
    tokio::select! {
        result = shutdown_signal() => result?,
        () = daemon.wait_for_shutdown() => {}
    }
    if let Some(tunnel) = reverse_tunnel.take() {
        tunnel.shutdown().await;
        tracing::info!(target: "coterm::remote", "Reverse SSH supervisor stopped");
    }
    daemon.shutdown().await?;
    tracing::info!(target: "coterm::remote", "Remote daemon stopped");
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(windows)]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    let mut ctrl_close = tokio::signal::windows::ctrl_close()?;
    let mut ctrl_logoff = tokio::signal::windows::ctrl_logoff()?;
    let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown()?;
    tokio::select! {
        _ = ctrl_c.recv() => Ok(()),
        _ = ctrl_break.recv() => Ok(()),
        _ = ctrl_close.recv() => Ok(()),
        _ = ctrl_logoff.recv() => Ok(()),
        _ = ctrl_shutdown.recv() => Ok(()),
    }
}

#[cfg(not(any(unix, windows)))]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    tokio::signal::ctrl_c().await
}

#[derive(Debug)]
enum Command {
    Serve,
    Status,
    Pair,
    DevicesList,
    DevicesRevoke(String),
    Stop,
    Help,
}

#[derive(Debug)]
struct Cli {
    command: Command,
    port: Option<u16>,
    data_dir: PathBuf,
    reverse_ssh: Option<String>,
    reverse_port: Option<u16>,
}

fn parse_arguments_for(
    arguments: Vec<String>,
    output: OutputMode,
) -> Result<Cli, Box<dyn std::error::Error>> {
    let cli = parse_arguments_from(arguments)?;
    if output == OutputMode::Windowless && !matches!(cli.command, Command::Serve | Command::Help) {
        return Err("coterm-headlessw only supports serve and its options.".into());
    }
    Ok(cli)
}

fn parse_arguments_from(
    arguments: impl IntoIterator<Item = String>,
) -> Result<Cli, Box<dyn std::error::Error>> {
    let mut arguments = arguments.into_iter();
    let first = arguments.next();
    let command = match first.as_deref() {
        None => Command::Serve,
        Some("serve") => Command::Serve,
        Some("status") => Command::Status,
        Some("pair") => Command::Pair,
        Some("stop") => Command::Stop,
        Some("devices") => match arguments.next().as_deref() {
            Some("list") => Command::DevicesList,
            Some("revoke") => Command::DevicesRevoke(
                arguments
                    .next()
                    .ok_or("Missing device id for devices revoke")?,
            ),
            _ => return Err("Usage: coterm-headless devices list|revoke <deviceId>".into()),
        },
        Some("-h" | "--help" | "help") => Command::Help,
        Some(option) if option.starts_with("--") => {
            let mut prefixed = vec![option.to_owned()];
            prefixed.extend(arguments);
            return parse_serve_options(prefixed);
        }
        Some(argument) => return Err(format!("Unknown command: {argument}").into()),
    };
    let mut cli = Cli {
        command,
        port: None,
        data_dir: platform_data_directory(),
        reverse_ssh: None,
        reverse_port: None,
    };
    parse_options(&mut arguments, &mut cli)?;
    validate_reverse_options(&cli)?;
    Ok(cli)
}

fn parse_serve_options(
    arguments: impl IntoIterator<Item = String>,
) -> Result<Cli, Box<dyn std::error::Error>> {
    let mut cli = Cli {
        command: Command::Serve,
        port: None,
        data_dir: platform_data_directory(),
        reverse_ssh: None,
        reverse_port: None,
    };
    parse_options(&mut arguments.into_iter(), &mut cli)?;
    validate_reverse_options(&cli)?;
    Ok(cli)
}

fn parse_options(
    arguments: &mut impl Iterator<Item = String>,
    cli: &mut Cli,
) -> Result<(), Box<dyn std::error::Error>> {
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--port" => {
                let value = arguments.next().ok_or("Missing value for --port")?;
                let port = value.parse::<u16>()?;
                if port == 0 {
                    return Err(DaemonError::InvalidPort(0).into());
                }
                DaemonConfig {
                    port,
                    ..DaemonConfig::default()
                }
                .validate()?;
                cli.port = Some(port);
            }
            "--reverse-ssh" => {
                cli.reverse_ssh = Some(arguments.next().ok_or("Missing value for --reverse-ssh")?);
            }
            "--reverse-port" => {
                let value = arguments.next().ok_or("Missing value for --reverse-port")?;
                cli.reverse_port = Some(value.parse::<u16>()?);
            }
            "--data-dir" => {
                cli.data_dir =
                    PathBuf::from(arguments.next().ok_or("Missing value for --data-dir")?);
            }
            "-h" | "--help" => cli.command = Command::Help,
            _ => return Err(format!("Unknown argument: {argument}").into()),
        }
    }
    Ok(())
}

fn validate_reverse_options(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    if cli.reverse_ssh.is_none() && cli.reverse_port.is_none() {
        return Ok(());
    }
    if !matches!(cli.command, Command::Serve | Command::Help) {
        return Err("--reverse-ssh/--reverse-port are valid only with serve.".into());
    }
    let alias = cli
        .reverse_ssh
        .as_deref()
        .ok_or("--reverse-port requires --reverse-ssh")?;
    if !is_valid_ssh_alias(alias) {
        return Err("SSH alias is empty, too long, starts with '-', or contains whitespace/control characters.".into());
    }
    validate_reverse_port(cli.reverse_port.unwrap_or(DEFAULT_REVERSE_PORT))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostPlatform {
    Windows,
    Unix,
    Other,
}

fn platform_data_directory() -> PathBuf {
    data_directory_for(
        if cfg!(windows) {
            HostPlatform::Windows
        } else if cfg!(unix) {
            HostPlatform::Unix
        } else {
            HostPlatform::Other
        },
        |name| std::env::var_os(name),
    )
}

fn data_directory_for(
    platform: HostPlatform,
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> PathBuf {
    match platform {
        HostPlatform::Windows => variable("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                variable("USERPROFILE")
                    .map(|profile| PathBuf::from(profile).join("AppData").join("Local"))
            })
            .unwrap_or_else(|| PathBuf::from("."))
            .join("coterm-headless"),
        HostPlatform::Unix => variable("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| variable("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("coterm-headless"),
        HostPlatform::Other => PathBuf::from(".coterm-headless"),
    }
}

fn admin_request(
    cli: &Cli,
    method: &str,
    path: &str,
) -> Result<(u16, Vec<u8>), Box<dyn std::error::Error>> {
    let (port, admin_secret) = admin_connection(cli)?;
    let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.write_all(format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{ADMIN_SECRET_HEADER}: {admin_secret}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    ).as_bytes())?;
    stream.flush()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    parse_http_response(&response)
}

fn admin_connection(cli: &Cli) -> Result<(u16, String), Box<dyn std::error::Error>> {
    let admin_secret = std::fs::read_to_string(cli.data_dir.join(ADMIN_SECRET_FILE))?
        .trim()
        .to_owned();
    if admin_secret.len() != 64 || !admin_secret.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Admin secret file is invalid.".into());
    }
    let port = match cli.port {
        Some(port) => port,
        None => {
            let runtime: RuntimeInfo =
                serde_json::from_slice(&std::fs::read(cli.data_dir.join(RUNTIME_FILE))?)?;
            runtime.port
        }
    };
    Ok((port, admin_secret))
}

fn parse_http_response(response: &[u8]) -> Result<(u16, Vec<u8>), Box<dyn std::error::Error>> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("Incomplete admin HTTP response")?;
    let headers = std::str::from_utf8(&response[..header_end])?;
    let mut lines = headers.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("Admin HTTP response omitted status")?
        .parse::<u16>()?;
    let chunked = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
        })
    });
    let body = &response[header_end + 4..];
    Ok((
        status,
        if chunked {
            decode_chunked(body)?
        } else {
            body.to_vec()
        },
    ))
}

fn decode_chunked(mut encoded: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut output = Vec::new();
    loop {
        let line_end = encoded
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("Invalid chunked admin response")?;
        let size_text = std::str::from_utf8(&encoded[..line_end])?
            .split(';')
            .next()
            .unwrap_or_default();
        let size = usize::from_str_radix(size_text.trim(), 16)?;
        encoded = &encoded[line_end + 2..];
        if size == 0 {
            return Ok(output);
        }
        if encoded.len() < size + 2 || &encoded[size..size + 2] != b"\r\n" {
            return Err("Invalid chunked admin response".into());
        }
        output.extend_from_slice(&encoded[..size]);
        encoded = &encoded[size + 2..];
    }
}

fn require_status(actual: u16, expected: u16) -> Result<(), Box<dyn std::error::Error>> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("Daemon admin request returned HTTP {actual}.").into())
    }
}

fn response_body(body: Vec<u8>) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(&body)?)
}

fn string_field<'a>(value: &'a Value, field: &str) -> Result<&'a str, Box<dyn std::error::Error>> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Admin response omitted {field}").into())
}

fn print_help() {
    println!(
        "coterm-headless [serve] [--port 18000-18999] [--data-dir DIR] [--reverse-ssh ALIAS] [--reverse-port 18421]\n\
         coterm-headless status [--port N] [--data-dir DIR]\n\
         coterm-headless pair [--port N] [--data-dir DIR]\n\
         coterm-headless devices list [--port N] [--data-dir DIR]\n\
         coterm-headless devices revoke <deviceId> [--port N] [--data-dir DIR]\n\
         coterm-headless stop [--port N] [--data-dir DIR]\n\
         Defaults: serve, port 18420, XDG/LOCALAPPDATA coterm-headless data directory."
    );
}

struct LogSinks {
    file: Mutex<File>,
    stderr: bool,
}

#[derive(Clone)]
struct RedactingMakeWriter {
    sinks: Arc<LogSinks>,
}

struct RedactingWriter {
    sinks: Arc<LogSinks>,
    buffer: Vec<u8>,
}

impl RedactingWriter {
    fn emit_complete_lines(&mut self) {
        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line = self.buffer.drain(..=newline).collect::<Vec<_>>();
            emit_redacted(&self.sinks, &line);
        }
    }
}

impl Write for RedactingWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(buffer);
        self.emit_complete_lines();
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            emit_redacted(&self.sinks, &self.buffer);
            self.buffer.clear();
        }
        Ok(())
    }
}

impl Drop for RedactingWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl<'a> MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            sinks: Arc::clone(&self.sinks),
            buffer: Vec::new(),
        }
    }
}

fn emit_redacted(sinks: &LogSinks, line: &[u8]) {
    let redacted = redact_egress(&String::from_utf8_lossy(line));
    if sinks.stderr {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(redacted.as_bytes());
        let _ = stderr.flush();
    }
    if let Ok(mut file) = sinks.file.lock() {
        let _ = file.write_all(redacted.as_bytes());
        let _ = file.flush();
    }
}

fn init_logging(data_dir: &Path, stderr: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(data_dir.join("daemon.log"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let writer = RedactingMakeWriter {
        sinks: Arc::new(LogSinks {
            file: Mutex::new(file),
            stderr,
        }),
    };
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(writer)
        .try_init()
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<Cli, Box<dyn std::error::Error>> {
        parse_arguments_from(arguments.iter().map(|argument| (*argument).to_owned()))
    }

    fn injected_data_directory(platform: HostPlatform, entries: &[(&str, &str)]) -> PathBuf {
        let environment = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), std::ffi::OsString::from(value)))
            .collect::<std::collections::BTreeMap<_, _>>();
        data_directory_for(platform, |name| environment.get(name).cloned())
    }

    #[test]
    fn windows_data_directory_uses_local_app_data_and_profile_fallback() {
        assert_eq!(
            injected_data_directory(
                HostPlatform::Windows,
                &[
                    ("LOCALAPPDATA", "C:\\Users\\example\\AppData\\Local"),
                    ("USERPROFILE", "C:\\Users\\example"),
                ],
            ),
            PathBuf::from("C:\\Users\\example\\AppData\\Local").join("coterm-headless")
        );
        assert_eq!(
            injected_data_directory(
                HostPlatform::Windows,
                &[("USERPROFILE", "C:\\Users\\example")],
            ),
            PathBuf::from("C:\\Users\\example")
                .join("AppData")
                .join("Local")
                .join("coterm-headless")
        );
    }

    #[test]
    fn unix_data_directory_prefers_xdg_then_home() {
        assert_eq!(
            injected_data_directory(
                HostPlatform::Unix,
                &[("XDG_DATA_HOME", "/var/tmp/xdg"), ("HOME", "/home/example")],
            ),
            PathBuf::from("/var/tmp/xdg/coterm-headless")
        );
        assert_eq!(
            injected_data_directory(HostPlatform::Unix, &[("HOME", "/home/example")]),
            PathBuf::from("/home/example/.local/share/coterm-headless")
        );
    }

    #[test]
    fn windowless_binary_accepts_only_serve_and_help() {
        for arguments in [
            vec![],
            vec!["serve".to_owned()],
            vec![
                "--port".to_owned(),
                "18431".to_owned(),
                "--data-dir".to_owned(),
                "test-data".to_owned(),
            ],
            vec!["--help".to_owned()],
        ] {
            assert!(parse_arguments_for(arguments, OutputMode::Windowless).is_ok());
        }
        for arguments in [vec!["pair"], vec!["stop"], vec!["devices", "list"]] {
            let arguments = arguments.into_iter().map(str::to_owned).collect();
            assert!(parse_arguments_for(arguments, OutputMode::Windowless).is_err());
        }
    }

    #[test]
    fn default_command_is_serve_and_all_port_guards_apply() {
        let cli = parse(&[]).unwrap();
        assert!(matches!(cli.command, Command::Serve));
        assert!(cli.data_dir.ends_with("coterm-headless"));
        assert!(parse(&["serve", "--port", "18431"]).is_ok());
        for port in [
            "17999", "19000", "0", "8787", "4003", "7681", "8799", "8800",
        ] {
            assert!(
                parse(&["serve", "--port", port]).is_err(),
                "accepted {port}"
            );
        }
    }

    #[test]
    fn reverse_options_validate_alias_ports_and_serve_scope() {
        let cli = parse(&["serve", "--reverse-ssh", "my-server"]).unwrap();
        assert_eq!(cli.reverse_ssh.as_deref(), Some("my-server"));
        assert_eq!(cli.reverse_port, None);
        let cli = parse(&[
            "--reverse-ssh",
            "my-server",
            "--reverse-port",
            "18422",
            "--port",
            "18431",
        ])
        .unwrap();
        assert_eq!(cli.reverse_port, Some(18_422));
        for arguments in [
            vec!["serve", "--reverse-port", "18421"],
            vec!["serve", "--reverse-ssh", "-bad"],
            vec!["serve", "--reverse-ssh", "two words"],
            vec![
                "serve",
                "--reverse-ssh",
                "my-server",
                "--reverse-port",
                "18420",
            ],
            vec![
                "serve",
                "--reverse-ssh",
                "my-server",
                "--reverse-port",
                "17999",
            ],
            vec!["pair", "--reverse-ssh", "my-server"],
        ] {
            assert!(parse(&arguments).is_err(), "accepted {arguments:?}");
        }
    }

    #[test]
    fn admin_commands_parse_device_id_and_explicit_data_dir() {
        let cli = parse(&[
            "devices",
            "revoke",
            "abc123",
            "--data-dir",
            "/tmp/coterm-test",
            "--port",
            "18431",
        ])
        .unwrap();
        assert!(matches!(cli.command, Command::DevicesRevoke(id) if id == "abc123"));
        assert_eq!(cli.data_dir, PathBuf::from("/tmp/coterm-test"));
        assert_eq!(cli.port, Some(18431));
        assert!(parse(&["devices", "revoke"]).is_err());
    }

    #[test]
    fn admin_http_parser_handles_chunked_json() {
        let (status, body) = parse_http_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3\r\n:1}\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"a\":1}");
    }
}
