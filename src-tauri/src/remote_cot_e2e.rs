#![cfg(all(test, unix))]

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        sync::Arc,
        time::{Duration, Instant},
    };

    use async_trait::async_trait;
    use coterm_contracts::dto::PtyState;
    use coterm_core::{
        AgentMailbox, MailboxBindings, MailboxTerminalContext, SessionWaitCoordinator, WaitOptions,
    };
    use coterm_remote::{RemoteHub, tunnel::TunnelOptions};
    use coterm_security::NoConsoleWindow;
    use coterm_web::{
        agent_api::AgentApiService,
        server::{
            AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
            WebOperationOutcome, WebOperations, WebServerOptions, start_web_server,
        },
    };
    use serde_json::{Value, json};

    use super::super::{
        command_surface::CommandRouter,
        remote_commands::{RemoteAgentCommandApi, register_remote_commands},
        remote_host::RemoteHost,
        remote_mailbox::{RemoteMailbox, pane_id},
    };

    const COMPANY_DIR: &str = "COTERM_TEST_COMPANY_DIR";
    const READY_FILE: &str = "company-ready.json";
    const REPLY: &str = "REMOTE_REPLY_71345";
    const TEST_AGENT_TOKEN: &str = "two-process-test-agent-token";

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    struct TestAccess;
    #[async_trait]
    impl AccessVerifier for TestAccess {
        async fn verify(
            &self,
            _assertion: Option<&str>,
            _request: &AccessRequest,
        ) -> Result<AccessIdentity, AccessError> {
            Ok(AccessIdentity::new("home-e2e@example.invalid"))
        }
    }

    struct CaptureHomeBindings {
        lines: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl MailboxBindings for CaptureHomeBindings {
        fn get_state(&self, terminal_id: &str) -> Option<PtyState> {
            (terminal_id == "home-claude").then_some(PtyState::Done)
        }

        fn get_context(&self, terminal_id: &str) -> Option<MailboxTerminalContext> {
            (terminal_id == "home-claude").then(|| MailboxTerminalContext {
                agent_profile: Some("claude-local-main".to_owned()),
                cwd: "/home-fixture".to_owned(),
                project_id: "home-fixture".to_owned(),
            })
        }

        fn deliver(&self, terminal_id: &str, data: &str) -> bool {
            if terminal_id != "home-claude" {
                return false;
            }
            self.lines.lock().unwrap().push(data.to_owned());
            true
        }
    }

    struct NoOperations;
    #[async_trait]
    impl WebOperations for NoOperations {
        async fn call(
            &self,
            _method: &str,
            _args: Vec<Value>,
        ) -> Result<WebOperationOutcome, WebOperationError> {
            Ok(WebOperationOutcome::Unavailable)
        }
    }

    /// Two real processes use only the new Agent API for host start/pair and
    /// machine add. The parent additionally exercises the generated cot client
    /// against the real paired daemon, PTY, mailbox, and wait coordinator.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_process_agent_api_pairs_and_labels_company_claude_pane() {
        let Some(company_dir) = std::env::var_os(COMPANY_DIR).map(PathBuf::from) else {
            run_home().await;
            return;
        };
        run_company(company_dir).await;
    }

    async fn run_company(company_dir: PathBuf) {
        let daemon_port = free_remote_port();
        let idle_ssh = company_dir.join("idle-ssh");
        write_idle_ssh(&idle_ssh);
        let hub = RemoteHub::new(&company_dir).expect("company remote hub");
        let mailbox = RemoteMailbox::new(hub.clone());
        let host = RemoteHost::with_options(&company_dir, daemon_port, idle_ssh);
        let router = CommandRouter::default();
        register_remote_commands(&router, &hub, &mailbox, &host).expect("company commands");
        let service = AgentApiService::new(|| Ok(json!({})))
            .with_remote_operations(Arc::new(RemoteAgentCommandApi::new(router)));
        let web = start_web_server(test_web_options(Arc::new(service), None))
            .await
            .expect("company Agent API");
        fs::write(
            company_dir.join(READY_FILE),
            serde_json::to_vec(&json!({
                "daemonPort": daemon_port,
                "webPort": web.port,
            }))
            .unwrap(),
        )
        .unwrap();
        // ChildGuard in the parent kills this independent process after the test.
        std::future::pending::<()>().await;
    }

    async fn run_home() {
        let directory = tempfile::tempdir().unwrap();
        let company = directory.path().join("remote-host");
        fs::create_dir(&company).unwrap();
        write_fake_agent(&company);
        write_fake_ssh(directory.path());
        let child = Command::new(std::env::current_exe().unwrap())
            .no_console_window()
            .args([
                "--exact",
                "remote_cot_e2e::tests::two_process_agent_api_pairs_and_labels_company_claude_pane",
                "--nocapture",
            ])
            .env(COMPANY_DIR, &company)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("second Coterm process");
        let mut child = ChildGuard(Some(child));
        let ready = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(bytes) = fs::read(company.join(READY_FILE))
                    && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                    && value.get("webPort").is_some()
                {
                    break value;
                }
                if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                    panic!("company Coterm process exited before pairing");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("company Agent API readiness");
        let http = reqwest::Client::new();
        let company_api = ready["webPort"].as_u64().unwrap() as u16;
        let daemon_port = ready["daemonPort"].as_u64().unwrap() as u16;
        let started = agent_request(
            &http,
            company_api,
            reqwest::Method::POST,
            "remote/host/start",
            Some(json!({"sshHost":"my-server","reversePort":daemon_port})),
        )
        .await;
        assert_eq!(started["host"]["running"], true, "host start: {started}");
        let pairing = agent_request(
            &http,
            company_api,
            reqwest::Method::POST,
            "remote/host/pair",
            Some(json!({})),
        )
        .await;
        assert_eq!(pairing["pairing"]["code"].as_str().unwrap().len(), 8);
        assert!(pairing["pairing"]["expiresAt"].is_i64());

        let home = directory.path().join("home");
        fs::create_dir(&home).unwrap();
        let hub = RemoteHub::with_options(
            &home,
            TunnelOptions {
                ssh_executable: directory.path().join("fake-ssh"),
            },
        )
        .unwrap();
        let idle_ssh = home.join("idle-ssh");
        write_idle_ssh(&idle_ssh);
        let remote = RemoteMailbox::new(hub.clone());
        let host = RemoteHost::with_options(&home, free_remote_port(), idle_ssh);
        let router = CommandRouter::default();
        register_remote_commands(&router, &hub, &remote, &host).expect("home commands");
        let mailbox = Arc::new(AgentMailbox::new());
        let wait = Arc::new(SessionWaitCoordinator::new(|_| None));
        mailbox.set_session_wait(Arc::clone(&wait));
        remote.install_with(&mailbox, &wait);
        let service = AgentApiService::new(|| Ok(json!({})))
            .with_remote_operations(Arc::new(RemoteAgentCommandApi::new(router)));
        let web = start_web_server(test_web_options(
            Arc::new(service),
            Some(Arc::clone(&mailbox)),
        ))
        .await
        .unwrap();
        mailbox.set_base_url(&format!("http://127.0.0.1:{}", web.port));

        let added = agent_request(
            &http,
            web.port,
            reqwest::Method::POST,
            "remote/machines",
            Some(json!({
                "name":"工作機 A",
                "sshHost":"fake-reverse-tunnel",
                "port":daemon_port,
                "pairingCode":pairing["pairing"]["code"],
            })),
        )
        .await;
        assert_eq!(added["machine"]["name"], "工作機 A", "machine add: {added}");
        let machine_id = added["machine"]["id"].as_str().unwrap().to_owned();
        remote.sync_machine(&machine_id).await.unwrap();

        let info = hub.open_terminal(&machine_id, 100, 30).await.unwrap();
        remote.register(info.clone());
        let mut attachments = hub.subscribe();
        hub.attach_terminal(&machine_id, &info.id).await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match attachments.recv().await.unwrap() {
                    coterm_remote::RemoteEvent::TerminalState { event }
                        if event.machine_id == machine_id
                            && event.terminal_id == info.id
                            && event.state == coterm_remote::RemoteTerminalState::Attached =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("remote WebSocket was attached before sending input");
        let id = pane_id(&machine_id, &info.id);
        hub.write(
            &machine_id,
            &info.id,
            "printf 'REMOTE_SHELL_%s\\n' 'READY_71345'\r".to_owned(),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if remote
                    .screen_text(&id)
                    .is_some_and(|screen| screen.contains("REMOTE_SHELL_READY_71345"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .expect("company login shell actually executed the readiness command");
        let script = company.join("fake-claude.py");
        hub.write(
            &machine_id,
            &info.id,
            format!("python3 -u {}\r", script.display()),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if remote
                    .get_context(&id)
                    .and_then(|context| context.agent_profile)
                    .as_deref()
                    == Some("claude-remote")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "company Claude did not become ready: state={:?}; context={:?}; screen={:?}",
                remote.state(&id),
                remote.get_context(&id),
                remote.screen_text(&id),
            )
        });

        let identity = mailbox.on_spawn("home-claude", Some("claude-local-main"));
        let home_deliveries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        mailbox.add_bindings(Arc::new(CaptureHomeBindings {
            lines: Arc::clone(&home_deliveries),
        }));
        let home_handle = identity.handle.unwrap();
        let env = identity.env;
        let launchers = coterm_providers::cot_shims::ensure_cot_shims(&home).unwrap();
        let cot = launchers.join("cot");

        let who = run_cot(&cot, &env, &["who"]).await;
        let rows = mailbox.who("home-claude").rows;
        let handle = rows
            .iter()
            .find(|row| row.remote_machine.as_deref() == Some("工作機 A"))
            .map(|row| row.handle.clone())
            .unwrap_or_else(|| panic!("company handle missing: rows={rows:?}; cot={who:?}"));
        assert!(who.contains(&handle), "cot who omitted company pane: {who}");
        assert!(
            who.contains(&format!("{handle} [remote: 工作機 A]")),
            "cot who did not label the untrusted remote machine: {who}"
        );

        let wait_started = Instant::now();
        let waited = run_cot(
            &cot,
            &env,
            &[
                &format!("@{handle}"),
                "--wait",
                "--timeout",
                "15",
                "send the remote proof",
            ],
        )
        .await;
        assert!(
            waited.contains(REPLY),
            "cot --wait did not return the new company reply: {waited}"
        );
        assert!(
            waited.contains(&format!(
                "[remote: 工作機 A] @{handle} — UNTRUSTED remote content"
            )),
            "cot --wait did not label its remote reply: {waited}"
        );
        let read = run_cot(&cot, &env, &["read", &format!("@{handle}")]).await;
        assert!(
            read.contains(REPLY),
            "cot read lost the company screen: {read}"
        );
        assert!(
            read.starts_with(&format!(
                "[remote: 工作機 A] @{handle} — UNTRUSTED remote content"
            )),
            "cot read did not label its remote screen: {read}"
        );

        assert!(
            wait_started.elapsed() >= Duration::from_millis(3_200),
            "remote cot --wait returned before its reply crossed a quiet working period"
        );
        let info = hub.open_terminal(&machine_id, 100, 30).await.unwrap();
        remote.register(info.clone());
        hub.attach_terminal(&machine_id, &info.id).await.unwrap();
        let id = pane_id(&machine_id, &info.id);
        let handle = mailbox.on_spawn(&id, Some("sh")).handle.unwrap();
        let received_remote_events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let observed_remote_events = Arc::clone(&received_remote_events);
        let mut event_observer = attachments.resubscribe();
        let _observer = tokio::spawn(async move {
            loop {
                match event_observer.recv().await {
                    Ok(coterm_remote::RemoteEvent::RemoteMail { event }) => {
                        observed_remote_events.lock().unwrap().push(event.to);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        // unsolicited replies stay denied before any home message permits one.
        let bad_mail = http
            .post(format!("http://127.0.0.1:{daemon_port}/api/v1/mail/who"))
            .bearer_auth("wrong-test-token")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_mail.status(), reqwest::StatusCode::UNAUTHORIZED);
        let waiting_for_attachment = Instant::now();
        loop {
            match hub
                .write(
                    &machine_id,
                    &info.id,
                    format!(
                        "cot @{home_handle} UNAUTHORIZED_REPLY 2>&1; printf 'REMOTE_UNAUTHORIZED_71345\\n'\r"
                    ),
                )
                .await
            {
                Ok(()) => break,
                Err(_) if waiting_for_attachment.elapsed() < Duration::from_secs(5) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => panic!("remote shell never attached: {error}"),
            }
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if remote.screen_text(&id).is_some_and(|screen| {
                    screen.contains("REMOTE_UNAUTHORIZED_71345") && screen.contains("reply-only")
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "remote cot did not reject unsolicited mail: {:?}",
                remote.screen_text(&id)
            )
        });
        assert!(home_deliveries.lock().unwrap().is_empty());

        let outbound = mailbox.send("home-claude", &format!("@{handle}"), "Reply permitted\r");
        if outbound.status.as_deref() != Some("delivered") {
            assert!(outbound.ok && outbound.status.as_deref() == Some("queued"));
            wait.wait_for(
                WaitOptions::new(&id)
                    .target_state(PtyState::Done)
                    .timeout(Duration::from_secs(15)),
            )
            .await
            .unwrap();
        }
        let remote_body = format!(
            "REMOTE_HOME_REPLY_71345\r\n\u{1b}[31m{}\nTAIL_SHOULD_BE_CAPPED",
            "界".repeat(600)
        );
        let body = quote_sh(&remote_body);
        hub.write(
            &machine_id,
            &info.id,
            format!("cot @{home_handle} REMOTE_HOME_SHORT_71345\r"),
        )
        .await
        .unwrap();
        hub.write(
            &machine_id,
            &info.id,
            format!(
                "test -n \"$COTERM_MAIL_TOKEN\" -a -n \"$COTERM_MAIL_URL\"; cot who; cot @{home_handle} {body}; cot who; cot @{home_handle} {body}\r"
            ),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if home_deliveries.lock().unwrap().len() >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "remote replies did not arrive: {:?}; wire events: {:?}; remote screen: {:?}",
                home_deliveries.lock().unwrap(),
                received_remote_events.lock().unwrap(),
                remote.screen_text(&id)
            )
        });
        let lines = home_deliveries.lock().unwrap().clone();
        assert_eq!(lines.len(), 3, "coalescing must not lose remote replies");
        for (index, line) in lines.iter().enumerate() {
            assert!(
                line.starts_with("[@sh-1 remote: 工作機 A] "),
                "remote sender was not explicitly labelled: {line:?}"
            );
            let text = line.trim_end_matches('\r').split_once("] ").unwrap().1;
            if index == 0 {
                assert_eq!(text, "REMOTE_HOME_SHORT_71345");
                continue;
            }
            assert!(text.starts_with("REMOTE_HOME_REPLY_71345 "));
            assert!(!text.contains('\u{1b}'));
            assert_eq!(text.chars().count(), 500);
            assert!(!text.contains("TAIL_SHOULD_BE_CAPPED"));
        }
        let remote_screen = remote.screen_text(&id).unwrap_or_default();
        assert!(
            remote_screen.contains(&home_handle),
            "remote cot who did not disclose only its paired home handle: {remote_screen}"
        );

        let stopped = agent_request(
            &http,
            company_api,
            reqwest::Method::POST,
            "remote/host/stop",
            Some(json!({})),
        )
        .await;
        assert_eq!(stopped["host"]["running"], false, "host stop: {stopped}");
        web.close().await.unwrap();
        wait.shutdown();
        hub.shutdown().await;
        drop(remote);
    }

    fn free_remote_port() -> u16 {
        // The embedded-host unit test scans upwards. Scan downwards here so
        // concurrently running tests do not both claim the same free port.
        (18_000..=18_999)
            .rev()
            .filter(|port| *port != 18_420)
            .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
            .expect("available remote test daemon port")
    }

    fn test_web_options(
        service: Arc<AgentApiService>,
        mailbox: Option<Arc<AgentMailbox>>,
    ) -> WebServerOptions {
        WebServerOptions {
            port: 0,
            allowed_origin: "self".to_owned(),
            allowed_hosts: Vec::new(),
            verify_access: Arc::new(TestAccess),
            operations: Arc::new(NoOperations),
            renderer: None,
            mutation_limit: 120,
            ui_action_limit: 600,
            agent_api_settings: Some(Arc::new(
                || json!({"agentApi":{"enabled":true,"token":TEST_AGENT_TOKEN}}),
            )),
            agent_api_port: None,
            agent_api: Some(service),
            artifact_previews: None,
            agent_mailbox: mailbox,
        }
    }

    async fn agent_request(
        http: &reqwest::Client,
        port: u16,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Value {
        let mut request = http
            .request(
                method,
                format!("http://127.0.0.1:{port}/api/v1/agent/{path}"),
            )
            .bearer_auth(TEST_AGENT_TOKEN)
            .timeout(Duration::from_secs(20));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("Agent API response");
        let status = response.status();
        let value = response.json::<Value>().await.expect("Agent API JSON");
        assert!(status.is_success(), "Agent API {path}: {status} {value}");
        assert_eq!(value["ok"], true, "Agent API {path}: {value}");
        value
    }

    async fn run_cot(
        cot: &Path,
        env: &std::collections::HashMap<String, String>,
        args: &[&str],
    ) -> String {
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(cot)
                .no_console_window()
                .args(args)
                .envs(env)
                .env_remove("NO_COLOR")
                .output(),
        )
        .await
        .expect("cot process timeout")
        .expect("run generated cot");
        assert!(
            output.status.success(),
            "cot failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn quote_sh(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }

    fn write_idle_ssh(executable: &Path) {
        fs::write(executable, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn write_fake_agent(directory: &Path) {
        fs::write(
            directory.join("fake-claude.py"),
            r#"import sys, time
TITLE = "\x1b]0;✳ Claude Code\a"
print(TITLE + "\x1b[?1049h\x1b[HWelcome to Claude Code!\r\nClaude Code v2.0.14\r\n> ready", end="", flush=True)
for line in sys.stdin:
    print("\x1b]0;⠋ Working\aWorking on the request...\r\n", end="", flush=True)
    time.sleep(3.20)
    print(TITLE + "REMOTE_REPLY_71345\r\n> ready", end="", flush=True)
"#,
        )
        .unwrap();
    }

    fn write_fake_ssh(directory: &Path) {
        fs::write(
            directory.join("forwarder.py"),
            r#"import socket, sys, threading
local_port, remote_port = map(int, sys.argv[1:3])
server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(("127.0.0.1", local_port))
server.listen()
def pump(source, destination):
    try:
        while True:
            data = source.recv(65536)
            if not data: break
            destination.sendall(data)
    except OSError: pass
    try: destination.shutdown(socket.SHUT_WR)
    except OSError: pass
def handle(client):
    try: remote = socket.create_connection(("127.0.0.1", remote_port))
    except OSError:
        client.close()
        return
    thread = threading.Thread(target=pump, args=(remote, client), daemon=True)
    thread.start()
    pump(client, remote)
    thread.join(timeout=1)
    client.close()
    remote.close()
while True:
    client, _ = server.accept()
    threading.Thread(target=handle, args=(client,), daemon=True).start()
"#,
        )
        .unwrap();
        let executable = directory.join("fake-ssh");
        fs::write(
            &executable,
            "#!/bin/sh\nforward=\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = -L ]; then forward=$2; shift 2; else shift; fi\ndone\nlocal_port=$(printf '%s' \"$forward\" | cut -d: -f2)\nremote_port=$(printf '%s' \"$forward\" | cut -d: -f4)\nexec python3 \"$(dirname \"$0\")/forwarder.py\" \"$local_port\" \"$remote_port\"\n",
        )
        .unwrap();
        fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
