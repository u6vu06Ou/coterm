//! Linux PTY latency benchmark: keystroke echo through bash/readline, a fake
//! full-screen TUI redraw, a Chinese commit, and an output flood.

#[cfg(target_os = "linux")]
mod linux {

    use std::{
        sync::mpsc::{Receiver, RecvTimeoutError},
        time::{Duration, Instant},
    };

    use coterm_contracts::dto::{ShellProfile, TerminalCreateInput};
    use coterm_terminal::{PtyEvent, PtyManager};
    use tempfile::TempDir;

    const READY: &str = "__COTERM_ECHO_BENCH_READY__";
    const TUI_READY: &str = "__COTERM_TUI_READY__";
    const TUI_EXIT: &str = "__COTERM_TUI_EXIT__";
    const FLOOD_DONE: &str = "__COTERM_FLOOD_DONE__";
    const TIMEOUT: Duration = Duration::from_secs(30);

    const FAKE_TUI: &str = r#"import os
import sys
import time
import tty

fd = sys.stdin.fileno()
saved = None
try:
    import termios
    saved = termios.tcgetattr(fd)
    tty.setraw(fd)
    os.write(1, b'\x1b[?1049h\x1b[2J\x1b[H__COTERM_TUI_READY__')
    frame = 0
    text = ''
    while True:
        data = os.read(fd, 1024)
        if not data or data == b'\x03':
            break
        text += data.decode('utf-8')
        frame += 1
        for part in range(20):
            prefix = '\x1b[?2026h' if part == 0 else ''
            suffix = '\x1b[?2026l' if part == 19 else ''
            done = f'__TUI_FRAME_{frame}_END__' if part == 19 else ''
            chunk = f'{prefix}\x1b[{part + 1};1H{part:02d}:{text}{done}{suffix}'
            os.write(1, chunk.encode('utf-8'))
            if part != 19:
                time.sleep(0.00075)
    os.write(1, b'__COTERM_TUI_EXIT__')
finally:
    if saved is not None:
        termios.tcsetattr(fd, termios.TCSADRAIN, saved)
    os.write(1, b'\x1b[?2026l\x1b[?1049l')
"#;

    fn receive_output_until(
        receiver: &Receiver<PtyEvent>,
        terminal_id: &str,
        marker: &str,
    ) -> (String, usize, Duration) {
        let started = Instant::now();
        let deadline = started + TIMEOUT;
        let mut output = String::new();
        let mut events = 0;
        while !output.contains(marker) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for {marker}");
            match receiver.recv_timeout(remaining) {
                Ok(PtyEvent::Output {
                    terminal_id: id,
                    data,
                    ..
                }) if id == terminal_id => {
                    events += 1;
                    output.push_str(&data);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => panic!("timed out after {output:?}"),
                Err(RecvTimeoutError::Disconnected) => panic!("PTY event channel disconnected"),
            }
        }
        (output, events, started.elapsed())
    }

    fn measure_frame(
        manager: &PtyManager,
        receiver: &Receiver<PtyEvent>,
        terminal_id: &str,
        input: &str,
        frame: usize,
    ) -> Duration {
        let marker = format!("__TUI_FRAME_{frame}_END__");
        let started = Instant::now();
        manager
            .write(terminal_id, input)
            .expect("write fake-TUI input");
        let deadline = started + TIMEOUT;
        loop {
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("no completed redraw for {input:?}: {error}"));
            if matches!(&event, PtyEvent::Output { terminal_id: id, data, .. } if id == terminal_id && data.contains(&marker))
            {
                return started.elapsed();
            }
        }
    }

    fn drain(receiver: &Receiver<PtyEvent>) {
        while receiver.try_recv().is_ok() {}
    }

    fn percentile(sorted: &[Duration], numerator: usize) -> Duration {
        let index = (sorted.len() * numerator).div_ceil(100).saturating_sub(1);
        sorted[index]
    }

    fn print_latencies(label: &str, latencies: &mut [Duration]) {
        latencies.sort_unstable();
        println!(
            "{label} chars={} p50={:.3}ms p95={:.3}ms max={:.3}ms",
            latencies.len(),
            percentile(latencies, 50).as_secs_f64() * 1_000.0,
            percentile(latencies, 95).as_secs_f64() * 1_000.0,
            latencies.last().expect("samples").as_secs_f64() * 1_000.0,
        );
    }

    pub fn main() {
        let directory = TempDir::new().expect("create isolated benchmark home");
        let home = directory.path().join("home");
        std::fs::create_dir(&home).expect("create home");
        std::fs::write(home.join(".bash_profile"), "PS1='$ '\n")
            .expect("write minimal bash profile");
        let tui_path = directory.path().join("fake_tui.py");
        std::fs::write(&tui_path, FAKE_TUI).expect("write fake full-screen TUI");

        // Deliberately use the same native shell integration path as production.
        let manager = PtyManager::with_environment([
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", "/bin/bash"),
            ("HOME", home.to_string_lossy().as_ref()),
            ("TERM", "xterm-256color"),
        ]);
        let receiver = manager.subscribe();
        let terminal = manager
            .create(TerminalCreateInput {
                project_id: "echo-latency-bench".to_owned(),
                profile: ShellProfile::Bash,
                cwd: directory.path().to_string_lossy().into_owned(),
                is_agent: true,
                agent_profile: Some("claude-official".to_owned()),
                ..TerminalCreateInput::default()
            })
            .expect("spawn real bash PTY");

        manager
            .write(
                &terminal.id,
                "bind 'set enable-bracketed-paste off'; printf '__COTERM_ECHO_BENCH_READY__\\n'\r",
            )
            .expect("prepare bash readline");
        receive_output_until(&receiver, &terminal.id, READY);
        drain(&receiver);

        let mut bash_latencies = Vec::new();
        for byte in b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWX" {
            let character = char::from(*byte);
            let started = Instant::now();
            manager
                .write(&terminal.id, &character.to_string())
                .expect("type one character");
            let deadline = started + TIMEOUT;
            loop {
                let event = receiver
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| panic!("no echo for {character:?}: {error}"));
                if matches!(&event, PtyEvent::Output { terminal_id: id, data, .. } if id == &terminal.id && data.contains(character))
                {
                    bash_latencies.push(started.elapsed());
                    break;
                }
            }
        }
        manager
            .write(&terminal.id, "\u{15}")
            .expect("clear readline");
        std::thread::sleep(Duration::from_millis(100));
        drain(&receiver);

        manager
            .write(
                &terminal.id,
                &format!("python3 {}\r", tui_path.to_string_lossy()),
            )
            .expect("launch fake synchronized-output TUI");
        receive_output_until(&receiver, &terminal.id, TUI_READY);
        drain(&receiver);

        let mut tui_latencies = Vec::new();
        for (index, byte) in b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWX"
            .iter()
            .enumerate()
        {
            tui_latencies.push(measure_frame(
                &manager,
                &receiver,
                &terminal.id,
                &char::from(*byte).to_string(),
                index + 1,
            ));
        }
        let chinese_latency = measure_frame(&manager, &receiver, &terminal.id, "中文", 51);
        manager.write(&terminal.id, "\u{3}").expect("exit fake TUI");
        receive_output_until(&receiver, &terminal.id, TUI_EXIT);
        std::thread::sleep(Duration::from_millis(100));
        drain(&receiver);

        let flood_started = Instant::now();
        manager
            .write(
                &terminal.id,
                "seq 1 20000; printf '__COTERM_FLOOD_%s__\\n' DONE\r",
            )
            .expect("start seq flood");
        let (_, events, _) = receive_output_until(&receiver, &terminal.id, FLOOD_DONE);
        let flood_elapsed = flood_started.elapsed();

        print_latencies("tui-sync-20-writes ascii", tui_latencies.as_mut_slice());
        print_latencies("tui-sync-20-writes chinese-commit", &mut [chinese_latency]);
        print_latencies("bash-echo", bash_latencies.as_mut_slice());
        println!(
            "flood lines=20000 events={} total={:.3}ms",
            events,
            flood_elapsed.as_secs_f64() * 1_000.0
        );
        manager.dispose();
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    eprintln!("echo_latency is a Linux PTY benchmark; run it on Linux.");
}
