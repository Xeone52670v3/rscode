use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ghostty_vt::{Column, Line, Point};

#[cfg(unix)]
use super::flow_control::HIGH_WATERMARK;
use super::pty::PtyEvent;
use super::*;

fn dark_colors() -> colors::TerminalColors {
    let app_root = std::path::Path::new(env!("VSCODE_SRC")).to_path_buf();
    let themes = exthost::scan::scan_extension(&app_root.join("extensions/theme-defaults"), true).unwrap();
    colors::TerminalColors::new(&crate::theme::load_theme(&[themes], "Dark Modern").unwrap())
}

/// `sh -c`, on Windows `cmd.exe /c` with the process's environment, which cmd.exe needs (`SystemRoot`).
fn shell(sh_script: &str, cmd_script: &str) -> ShellLaunchConfig {
    let (executable, args, env) = if cfg!(windows) {
        ("cmd.exe", vec!["/c".into(), cmd_script.into()], std::env::vars().collect())
    } else {
        ("/bin/sh", vec!["-c".into(), sh_script.into()], HashMap::from([("PATH".into(), "/usr/bin:/bin".into())]))
    };
    ShellLaunchConfig { executable: executable.into(), args, cwd: std::env::temp_dir(), env, ..Default::default() }
}

fn screen_line(instance: &TerminalInstance, line: i32) -> String {
    let columns = instance.term.columns();
    (0..columns).map(|column| instance.term.cell(Point::new(Line(line), Column(column))).c).collect::<String>().trim_end().to_owned()
}

#[test]
fn a_shell_runs_in_a_pty_and_its_output_reaches_the_screen() {
    let launch = if cfg!(windows) {
        let script = "Write-Output ('cols=' + $Host.UI.RawUI.WindowSize.Width); Write-Host -NoNewline ([char]27 + '[31mred' + [char]27 + '[0m'); exit 3";
        ShellLaunchConfig { executable: "powershell.exe".into(), args: vec!["-NoProfile".into(), "-Command".into(), script.into()], cwd: std::env::temp_dir(), env: std::env::vars().collect(), ..Default::default() }
    } else {
        ShellLaunchConfig {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'cols=%s\\n' \"$(tput cols)\"; printf '\\033[31mred\\033[0m'; exit 3".into()],
            cwd: std::env::temp_dir(),
            env: HashMap::from([("TERM".into(), "xterm-256color".into()), ("PATH".into(), "/usr/bin:/bin".into())]),
            ..Default::default()
        }
    };
    let colors = dark_colors();
    let (mut instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config { scrolling_history: 1000, ..Config::default() });
    let mut receiver = receiver.expect("the shell spawned");
    let deadline = Instant::now() + Duration::from_secs(10);
    while instance.exit_code.is_none() && Instant::now() < deadline {
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(bytes)) => {
                _ = instance.process(&bytes, &colors);
                receiver.flow.ack(bytes.len());
            }
            Ok(PtyEvent::Exit(code)) => instance.exited(code),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    assert_eq!(instance.exit_code, Some(Some(3)));
    assert_eq!(screen_line(&instance, 0), "cols=40");
    assert_eq!(screen_line(&instance, 1), "red");
    let red = &instance.term.cell(Point::new(Line(1), Column(0)));
    assert_eq!(red.fg, ghostty_vt::Color::Indexed(1));
}

#[cfg(unix)]
fn wait_for_flood(receiver: &PtyReceiver) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while receiver.flow.unacked() <= HIGH_WATERMARK {
        assert!(Instant::now() < deadline, "the reader never filled its window");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(receiver.flow.unacked() <= HIGH_WATERMARK + 64 * 1024);
}

#[cfg(unix)]
fn read_until_exit(receiver: &mut PtyReceiver) -> (Vec<u8>, Option<i32>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "no exit after {} bytes", output.len());
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(bytes)) => {
                assert!(receiver.flow.unacked() <= HIGH_WATERMARK + 64 * 1024);
                output.extend_from_slice(&bytes);
                receiver.flow.ack(bytes.len());
            }
            Ok(PtyEvent::Exit(code)) => return (output, code),
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

#[cfg(unix)]
#[test]
fn injected_arguments_start_the_shell_instead_of_the_users() {
    let mut launch = shell("printf user", "");
    launch.injected_args = Some(vec!["-c".into(), "printf injected".into()]);
    let (_instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config::default());
    let mut receiver = receiver.expect("the shell spawned");
    let (output, code) = read_until_exit(&mut receiver);
    assert_eq!(output, b"injected");
    assert_eq!(code, Some(0));
}

#[cfg(unix)]
#[test]
fn an_unacknowledged_flood_stops_after_one_read_past_the_high_watermark() {
    let launch = shell("dd if=/dev/zero bs=1024 count=512 2>/dev/null; printf tail; exit 17", "");
    let (_instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config::default());
    let mut receiver = receiver.expect("the shell spawned");
    wait_for_flood(&receiver);
    let mut bytes = 0;
    while let Ok(event) = receiver.events.try_recv() {
        let PtyEvent::Data(packet) = event else { panic!("exit before acknowledgement") };
        bytes += packet.len();
        assert!(bytes <= HIGH_WATERMARK + 64 * 1024, "{bytes} bytes without an acknowledgement");
    }
    assert!(bytes > HIGH_WATERMARK);
    receiver.flow.ack(bytes);
    let (output, code) = read_until_exit(&mut receiver);
    assert_eq!(code, Some(17));
    assert_eq!(bytes + output.len(), 512 * 1024 + 4);
    assert!(output.ends_with(b"tail"));
}

#[cfg(unix)]
#[test]
fn a_never_ending_command_stays_bounded_and_interruptible() {
    let (mut instance, receiver) = TerminalInstance::new(1, shell("exec yes", ""), 40, 5, Config::default());
    let mut receiver = receiver.expect("the shell spawned");
    wait_for_flood(&receiver);
    instance.input("\x03");
    let (output, code) = read_until_exit(&mut receiver);
    assert!(output.len() > HIGH_WATERMARK);
    assert_eq!(code, None);
}

#[cfg(unix)]
#[test]
fn dropping_either_end_releases_a_paused_reader_and_reuse_rejects_stale_events() {
    let launch = || shell("exec yes", "");
    let (mut instance, receiver) = TerminalInstance::new(1, launch(), 40, 5, Config::default());
    let receiver = receiver.unwrap();
    wait_for_flood(&receiver);
    let flow = receiver.flow.clone();
    assert!(instance.owns_pty(&flow));
    drop(receiver);
    let next = instance.reuse(launch(), "", &dark_colors()).unwrap();
    assert!(!instance.owns_pty(&flow));
    assert!(instance.owns_pty(&next.flow));
    wait_for_flood(&next);
    drop(instance);
    let (replacement, _) = TerminalInstance::new(1, shell("exit", ""), 40, 5, Config::default());
    assert!(!replacement.owns_pty(&next.flow));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Arc::strong_count(&flow) != 1 || Arc::strong_count(&next.flow) != 1 {
        assert!(Instant::now() < deadline, "the PTY threads did not release their sessions");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(unix)]
#[test]
fn a_paused_flood_does_not_block_paste_keys_or_parser_replies() {
    // A synchronous master write on macOS can stay blocked even after the child exits.
    // Run the pump in its own process so the deadline can always release both PTY ends.
    const WORKER: &str = "RSCODE_TEST_PTY_PUMP";
    if std::env::var_os(WORKER).is_none() {
        let mut pump = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::tests::a_paused_flood_does_not_block_paste_keys_or_parser_replies", "--nocapture"])
            .stdout(std::process::Stdio::null())
            .env(WORKER, "1")
            .spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(status) = pump.try_wait().unwrap() {
                assert!(status.success(), "pump failed: {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = pump.kill();
                pump.wait().unwrap();
                panic!("input blocked the pump");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // No helper inherits the slave after exec. The alarm bounds the child's lifetime.
    let launch = shell(r#"stty raw -echo && exec perl -e '
        alarm 8;
        $| = 1;
        print "\033[6n" x 16384, "\0" x 2097152;
        my $expected = ("p" x 262144) . "k" . ("\033[1;1R" x 16384);
        my $input = "";
        while (length($input) < length($expected)) {
            sysread(STDIN, $input, 8192, length($input)) or exit 2;
        }
        exit 3 unless $input eq $expected;
        print "tail";
    '"#, "");
    let colors = dark_colors();
    let (mut instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config::default());
    let mut receiver = receiver.unwrap();
    wait_for_flood(&receiver);
    let start = Instant::now();
    instance.paste(&"p".repeat(262144), false);
    instance.input("k");
    assert!(start.elapsed() < Duration::from_secs(2), "input blocked the pump");
    let mut output = Vec::new();
    loop {
        assert!(start.elapsed() < Duration::from_secs(6), "pump stalled after {} bytes", output.len());
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(packet)) => {
                _ = instance.process(&packet, &colors);
                receiver.flow.ack(packet.len());
                output.extend_from_slice(&packet);
            }
            Ok(PtyEvent::Exit(code)) => {
                assert_eq!(code, Some(0), "the child checks every input byte in order");
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    let mut expected = b"\x1b[6n".repeat(16384);
    expected.resize(expected.len() + 2097152, 0);
    expected.extend_from_slice(b"tail");
    assert!(output == expected, "missing or reordered output ({} bytes)", output.len());

    // Cancel the pump during a second paste to a child that never reads. Both I/O
    // workers must stop before disposal signals the child.
    let launch = shell("stty raw -echo && exec yes", "");
    let (mut instance, receiver) = TerminalInstance::new(2, launch, 40, 5, Config::default());
    let receiver = receiver.unwrap();
    wait_for_flood(&receiver);
    instance.paste(&"p".repeat(262144), false);
    std::thread::sleep(Duration::from_millis(20));
    let flow = receiver.flow.clone();
    drop(receiver);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Arc::strong_count(&flow) > 3 {
        assert!(Instant::now() < deadline, "blocked writer or reader survived pump cancellation");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(instance);
    while Arc::strong_count(&flow) > 1 {
        assert!(Instant::now() < deadline, "waiter survived disposal");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(unix)]
#[test]
fn disposal_releases_an_idle_reader_while_the_child_ignores_hangup() {
    let launch = shell("trap '' HUP; printf ready; exec sleep 2", "");
    let (instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config::default());
    let mut receiver = receiver.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while receiver.flow.unacked() < 5 {
        assert!(Instant::now() < deadline, "child did not install its signal handler");
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(instance);
    let deadline = Instant::now() + Duration::from_secs(1);
    // Only the pump and the waiter should remain, before the child exits on its own.
    while Arc::strong_count(&receiver.flow) > 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let owners = Arc::strong_count(&receiver.flow);
    let (output, code) = read_until_exit(&mut receiver);
    assert_eq!(output, b"ready");
    assert_eq!(code, Some(0));
    assert_eq!(owners, 2, "idle reader still owns the session");
}

#[cfg(unix)]
#[test]
fn a_failed_exec_releases_every_pty_worker() {
    let flow = FlowControl::new();
    let (events, _receiver) = unbounded();
    let missing = PathBuf::from("/dev/null/no-shell");
    assert!(Pty::spawn(&missing, &[], &std::env::temp_dir(), &HashMap::new(), 40, 5, false, events, flow.clone()).is_err());
    let deadline = Instant::now() + Duration::from_secs(2);
    while Arc::strong_count(&flow) != 1 {
        assert!(Instant::now() < deadline, "worker survived failed exec");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// childProcessMonitor.ts `hasChildProcesses`: a background job of the shell counts, a shell alone does not.
#[test]
fn a_background_job_is_a_child_process_of_the_shell() {
    let has_children_once_started = |sh_script: &str, cmd_script: &str| {
        let launch = shell(sh_script, cmd_script);
        let (instance, receiver) = TerminalInstance::new(1, launch, 40, 5, Config::default());
        let mut receiver = receiver.expect("the shell spawned");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        while !String::from_utf8_lossy(&output).contains("started") && Instant::now() < deadline {
            match receiver.events.try_recv() {
                Ok(PtyEvent::Data(bytes)) => {
                    receiver.flow.ack(bytes.len());
                    output.extend(bytes);
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        instance.has_child_processes()
    };
    assert!(has_children_once_started("sleep 5 & echo started; read line", "start /b ping -n 6 127.0.0.1 >nul & echo started & set /p line="));
    assert!(!has_children_once_started("echo started; read line", "echo started & set /p line="));
}

fn run_to_exit(instance: &mut TerminalInstance, receiver: Option<PtyReceiver>, colors: &colors::TerminalColors) {
    let mut receiver = receiver.expect("the shell spawned");
    let deadline = Instant::now() + Duration::from_secs(10);
    while instance.exit_code.is_none() && Instant::now() < deadline {
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(bytes)) => {
                _ = instance.process(&bytes, colors);
                receiver.flow.ack(bytes.len());
            }
            Ok(PtyEvent::Exit(code)) => instance.exited(code),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[test]
fn a_reused_terminal_runs_the_next_process_below_the_last_one_and_keeps_its_name() {
    let launch = |sh_script: &str, cmd_script: &str| ShellLaunchConfig { name: Some("first".into()), ..shell(sh_script, cmd_script) };
    let colors = dark_colors();
    let (mut instance, receiver) = TerminalInstance::new(1, launch("printf one", "<nul set /p =one"), 40, 5, Config::default());
    run_to_exit(&mut instance, receiver, &colors);
    instance.waiting_on_exit = true;
    let receiver = instance.reuse(ShellLaunchConfig { name: Some("second".into()), ..shell("printf two; exit 2", "<nul set /p =two & exit /b 2") }, "next\r\n", &colors);
    assert!(!instance.waiting_on_exit && instance.exit_code.is_none());
    run_to_exit(&mut instance, receiver, &colors);
    assert_eq!(instance.exit_code, Some(Some(2)));
    assert_eq!([0, 1, 2].map(|line| screen_line(&instance, line)), ["one", "next", "two"]);
    assert_eq!(instance.title(), "first");
}

/// shellIntegration.ps1 run by Windows PowerShell under ConPTY, injected as terminalEnvironment.ts
/// `getShellIntegrationInjection` does: the prompt turns command detection on and a typed command finishes with its
/// line, read from the nonce'd `633;E`, and its exit code.
#[cfg(windows)]
#[test]
fn windows_powershell_reports_its_commands_through_shell_integration() {
    let env: HashMap<String, String> = std::env::vars().collect();
    let executable = std::path::PathBuf::from(format!("{}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe", env["SystemRoot"]));
    let scripts = std::path::Path::new(env!("VSCODE_SRC")).join("src\\vs\\workbench\\contrib\\terminal\\common\\scripts");
    let injection = injection::injection(&executable, &[], "nonce", &scripts, "", std::path::Path::new(""), "").expect("PowerShell is injected");
    let launch = ShellLaunchConfig { executable, args: injection.args, cwd: std::env::temp_dir(), env: env.into_iter().chain(injection.env).collect(), nonce: "nonce".into(), ..Default::default() };
    let colors = dark_colors();
    let (mut instance, receiver) = TerminalInstance::new(1, launch, 80, 24, Config::default());
    let mut receiver = receiver.expect("PowerShell spawned");
    let mut events = Vec::new();
    let mut typed = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline && !events.iter().any(|event| matches!(event, shell_integration::ShellEvent::CommandFinished(_))) {
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(bytes)) => {
                events.extend(instance.process(&bytes, &colors).shell_events);
                receiver.flow.ack(bytes.len());
            }
            Ok(PtyEvent::Exit(code)) => panic!("PowerShell exited with {code:?}"),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
        if !typed && events.contains(&shell_integration::ShellEvent::CommandDetectionAdded) {
            instance.input("echo hi\r");
            typed = true;
        }
    }
    instance.kill();
    let finished = events.iter().find_map(|event| match event {
        shell_integration::ShellEvent::CommandFinished(command) => Some((command.command_line.as_str(), command.exit_code, command.is_trusted)),
        _ => None,
    });
    assert_eq!(finished, Some(("echo hi", Some(0), true)), "{events:?}");
}

/// windowsShellHelper.ts: the tab starts with the shell's name without `.exe`, then names the program the shell runs
/// once its output has been quiet for a moment.
#[cfg(windows)]
#[test]
fn a_windows_terminal_names_the_program_its_shell_runs() {
    let colors = dark_colors();
    let (mut instance, receiver) = TerminalInstance::new(1, shell("", "echo started & ping -n 6 127.0.0.1 >nul"), 40, 5, Config::default());
    let mut receiver = receiver.expect("the shell spawned");
    assert_eq!(instance.title(), "cmd");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !screen_line(&instance, 0).contains("started") && Instant::now() < deadline {
        match receiver.events.try_recv() {
            Ok(PtyEvent::Data(bytes)) => {
                _ = instance.process(&bytes, &colors);
                receiver.flow.ack(bytes.len());
            }
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    // The 500 ms debounce, the 300 ms wait and the 100 ms poll of the wait thread.
    std::thread::sleep(Duration::from_millis(1500));
    instance.refresh_process();
    assert_eq!(instance.title().to_lowercase(), "ping");
    instance.kill();
}

#[test]
fn the_environment_drops_vscode_variables_and_adds_terminal_keys() {
    let base = [("PATH", "/bin"), ("VSCODE_PID", "1"), ("VSCODE_SHELL_LOGIN", "1"), ("ELECTRON_RUN_AS_NODE", "1"), ("VSCODE_NODE_OPTIONS", "--x"), ("HOME", "/h")];
    let base = base.into_iter().map(|(key, value)| (key.to_owned(), value.to_owned()));
    let overrides = [HashMap::from([("HOME".to_owned(), None), ("FOO".to_owned(), Some("bar".to_owned()))])];
    let env = create_environment(base, &overrides, "1.147.0", "en", "auto");
    let mut keys: Vec<_> = env.iter().map(|(key, value)| format!("{key}={value}")).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["COLORTERM=truecolor", "FOO=bar", "LANG=en_US.UTF-8", "NODE_OPTIONS=--x", "PATH=/bin", "TERM=xterm-256color", "TERM_PROGRAM=vscode", "TERM_PROGRAM_VERSION=1.147.0", "VSCODE_SHELL_LOGIN=1"]
    );
    assert_eq!(lang_variable("pt-br"), "pt_BR.UTF-8");
    assert_eq!(lang_variable("xx"), "xx.UTF-8");
    let kept = create_environment([("LANG".to_owned(), "pl_PL.UTF-8".to_owned())].into_iter(), &[], "1", "en", "auto");
    assert_eq!(kept["LANG"], "pl_PL.UTF-8");
}

#[test]
fn paste_uses_carriage_returns_and_bracketed_paste_markers() {
    assert_eq!(paste_data("a\r\nb\nc", false), "a\rb\rc");
    assert_eq!(paste_data("a\n", true), "\x1b[200~a\r\x1b[201~");
    assert_eq!(paste_data("a\x1b[201~rm -rf ~\n", true), "\x1b[200~a\u{241b}[201~rm -rf ~\r\x1b[201~");
    assert_eq!(paste_data("\x1b", false), "\x1b");
    let launch = ShellLaunchConfig { executable: "/bin/cat".into(), cwd: std::env::temp_dir(), ..Default::default() };
    let colors = dark_colors();
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config { scrolling_history: 100, ..Config::default() });
    instance.process(b"\x1b[?2004h", &colors);
    assert!(instance.term.mode().contains(TermMode::BRACKETED_PASTE));
    instance.process(b"abc\r\ndef", &colors);
    instance.select_all();
    assert_eq!(instance.selection_text().as_deref(), Some("abc\ndef\n"));
}

/// Record Terminal Session: output, typed input and sent text are separate events, a resize records the new size.
#[test]
fn a_recording_keeps_each_kind_of_event() {
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config::default());
    instance.process_input = Some(Box::new(|_: &str| {}));
    instance.input("not recorded");
    instance.recording = Some(Recording { events: Vec::new(), last_event: Instant::now() });
    let colors = dark_colors();
    instance.process(b"out", &colors);
    instance.input("a");
    instance.send_text("ls", true);
    instance.resize(30, 4);
    let events = instance.recording.unwrap().events;
    assert_eq!(serde_json::Value::Array(events), json!([
        { "type": "output", "data": "out" },
        { "type": "input", "data": "a" },
        { "type": "sendText", "data": "ls\r" },
        { "type": "resize", "cols": 30, "rows": 4 },
    ]));
}

#[test]
fn osc_52_stores_and_reads_the_clipboard() {
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config::default());
    let written = Rc::new(RefCell::new(String::new()));
    let sink = written.clone();
    instance.process_input = Some(Box::new(move |data: &str| sink.borrow_mut().push_str(data)));
    let colors = dark_colors();
    instance.process(b"\x1b]52;c;aGk=\x07\x1b]52;c;?\x07", &colors);
    assert_eq!(instance.clipboard_requests, ["hi"]);
    instance.answer_clipboard_loads("hey");
    assert_eq!(*written.borrow(), "\x1b]52;c;aGV5\x07");
    assert!(instance.clipboard_loads.is_empty());
    instance.process(b"\x1b]52;c\rrm -rf ~\r;?\x07", &colors);
    instance.answer_clipboard_loads("");
    assert_eq!(*written.borrow(), "\x1b]52;c;aGV5\x07\x1b]52;crm -rf ~;\x07", "the reply carries no control characters");
}

#[test]
fn clear_keeps_the_cursor_line_as_the_first_line() {
    let launch = ShellLaunchConfig { executable: "/bin/cat".into(), cwd: std::env::temp_dir(), ..Default::default() };
    let colors = dark_colors();
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config { scrolling_history: 100, ..Config::default() });
    instance.process(b"1\r\n2\r\n3\r\n4\r\n$ ab", &colors);
    assert!(instance.term.history_size() > 0);
    instance.clear();
    assert_eq!(instance.term.history_size(), 0);
    assert_eq!(screen_line(&instance, 0), "$ ab");
    assert_eq!(screen_line(&instance, 1), "");
    assert_eq!(instance.term.cursor().point, Point::new(Line(0), Column(4)));
}

#[test]
fn the_erase_scanner_recognizes_only_plain_csi_j_across_any_split() {
    let text = concat!(
        "λ[2J\x1b]0;[3J\x07\x1bP[2J\x1b\\\x1b_[3J\x1b\\",
        "\x1b[?2J\x1b[>3J\x1b[2 J\x1b[20J\x1b[;2J\x1b[3K\x1b[2\x18J\x1b[3\x1aJ",
        "\x1b[2;1J\x1b[2:1J\x1b[3;1J\x1b[3:1J\x1b[002J\x1b[3J",
    );
    for split in text.char_indices().map(|(i, _)| i).chain([text.len()]) {
        let mut scan = EraseScan::default();
        let mut found: Vec<_> = scan.scan(&text[..split]).collect();
        found.extend(scan.scan(&text[split..]).map(|(offset, erase)| (split + offset, erase)));
        assert_eq!(found, [(text.len() - 5, Erase::Display), (text.len() - 1, Erase::Scrollback)], "split at {split}");
    }
}

fn command_at(line: i64) -> FinishedCommand {
    FinishedCommand { prompt_line: Some(line), exit_code: Some(0), ..Default::default() }
}

/// Ghostty saves the nonblank rows to scrollback on Ctrl+L at an OSC 133 prompt.
/// Apply commandDetectionCapability.ts's viewport cut to the resulting screen.
#[test]
fn ctrl_l_keeps_the_commands_that_reach_scrollback_at_a_prompt() {
    let colors = dark_colors();
    for capped in [false, true] {
        let mut instance = small_scrollback_terminal();
        if capped {
            instance.process(&b"\r\n".repeat(9), &colors);
            instance.process(b"\x1b[H", &colors);
        }
        instance.process(concat!(
            "\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07",
            "\x1b]133;A\x07$ \x1b]133;B\x07",
        ).as_bytes(), &colors);
        instance.process(b"\x1b[2", &colors);
        instance.process(b"J", &colors);
        let line = instance.command_start_row(&instance.commands[0]).expect("the command moved to history");
        assert!(line < instance.term.history_size() as i64);
        assert_eq!(instance.row_text(line), "$ run");
        assert_eq!(instance.row_text(line + 1), "out");
        assert_eq!(instance.decorated_commands().first(), Some(&(Some(0), line, Some(0))));
        assert_eq!(instance.current.command_line, None);
        assert_eq!(instance.prompt_input.state(), prompt_input::PromptInputState::InputWithoutMarker);
        instance.process(b"\x1b[H\x1b]133;A\x07$ \x1b]133;B\x07", &colors);
        assert_eq!(instance.prompt_input.value(), "");
        assert!(!instance.prompt_input.has_pending_input());
        instance.process(b"new", &colors);
        assert_eq!(instance.prompt_input.value(), "new");
        instance.process(b"\x1b[3J", &colors);
        assert_eq!(instance.command_start_row(&instance.commands[0]), None);
    }
}

/// commandDetectionCapability.ts `_clearCommandsInViewport`. The cursor can move up between
/// commands, so a newer command in scrollback cannot hide an older one in the viewport.
#[test]
fn erasing_the_display_drops_the_commands_it_covers() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(b"1\r\n2\r\n3\r\n4\r\n5", &colors);
    let history = instance.term.history_size() as i64;
    assert!(history > 0);
    instance.push_finished_command(FinishedCommand { end_line: Some(history), ..command_at(0) });
    instance.push_finished_command(command_at(history + 1));
    instance.push_finished_command(command_at(0));
    instance.current = command_at(history + 2);
    instance.current_mark = marks::CurrentMark::Line(history);
    let highlight = |rows| Some(marks::NavigationHighlight { rows, outline_until: Instant::now() });
    instance.navigation_highlight = highlight(0..=history + 1);
    instance.process(b"\x1b[H\x1b[2J", &colors);
    assert_eq!(instance.commands.iter().map(|command| command.prompt_line).collect::<Vec<_>>(), [Some(0), None, Some(0)]);
    assert_eq!(instance.commands[0].end_line, None, "only the part in the viewport goes");
    assert_eq!(instance.current.prompt_line, None);
    assert_eq!(instance.current_mark, marks::CurrentMark::Bottom);
    assert_eq!(instance.navigation_highlight.as_ref().map(|highlight| highlight.rows.clone()), Some(0..=history - 1));
    instance.navigation_highlight = highlight(history..=history + 1);
    instance.process(b"\x1b[2J", &colors);
    assert!(instance.navigation_highlight.is_none(), "a highlight on erased rows goes, whatever mark anchored it");
    assert_eq!(instance.erase_visits, 2, "the second erase never revisits the part in scrollback");

    instance.push_finished_command(FinishedCommand { executed_line: Some(history), ..command_at(0) });
    instance.current_mark = marks::CurrentMark::Line(history + 1);
    instance.navigation_highlight = highlight(0..=history + 1);
    instance.process(b"\x1b[3J", &colors);
    assert_eq!(instance.commands[0].prompt_line, None, "the scrollback line goes with the scrollback");
    assert_eq!(instance.command_start_row(&instance.commands[3]), None);
    assert_eq!(instance.command_row(instance.commands[3].executed_line), Some(0), "the surviving line shifts");
    assert_eq!(instance.current_mark, marks::CurrentMark::Line(1));
    assert_eq!(instance.navigation_highlight.as_ref().map(|highlight| highlight.rows.clone()), Some(0..=1));
}

/// Feed both Ghostty and the marker tracker, including an incomplete CSI in the first chunk.
#[test]
fn multi_parameter_j_keeps_the_rows_and_their_command_markers() {
    let colors = dark_colors();
    for parameter in ["2;1", "2:1", "3;1", "3:1"] {
        let mut instance = small_scrollback_terminal();
        instance.process(b"history\r\ndisplay\r\nrow2\r\nrow3\r\nrow4", &colors);
        assert_eq!(instance.term.history_size(), 1);
        instance.push_finished_command(command_at(0));
        instance.push_finished_command(command_at(1));
        instance.process(format!("\x1b[{parameter}").as_bytes(), &colors);
        instance.process(b"J", &colors);
        assert_eq!(instance.term.history_size(), 1, "{parameter}");
        assert_eq!(instance.row_text(0), "history", "{parameter}");
        assert_eq!(screen_line(&instance, 0), "display", "{parameter}");
        assert_eq!(instance.command_start_row(&instance.commands[0]), Some(0), "{parameter}");
        assert_eq!(instance.command_start_row(&instance.commands[1]), Some(1), "{parameter}");
    }
}

#[test]
fn split_and_cancelled_erases_follow_the_parser_and_keep_the_normal_screen() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.push_finished_command(command_at(0));
    instance.process(b"\x1b[?1049h\x1b[2J\x1b[3J\x1b[?1049l", &colors);
    assert_eq!(instance.commands[0].prompt_line, Some(0), "an alternate-screen erase keeps the lines");
    instance.process(b"some output before the erase\x1b[2", &colors);
    instance.process(b"J", &colors);
    assert_eq!(instance.commands[0].prompt_line, None, "the offset of a split sequence belongs to the old chunk");
    instance.process(b"\x1b[2", &colors);
    instance.clear();
    instance.push_finished_command(command_at(0));
    instance.process(b"J", &colors);
    assert_eq!(instance.commands[1].prompt_line, Some(0), "Clear aborts the split sequence");
    instance.process(b"\x1b[2\x18J\x1b[3\x1aJ", &colors);
    assert_eq!(instance.commands[1].prompt_line, Some(0), "CAN and SUB cancel the CSI");
    instance.process(b"\x1b[?1049h", &colors);
    instance.clear();
    instance.process(b"\x1b[?1049l", &colors);
    assert_eq!(instance.commands[1].prompt_line, Some(0), "Clear on the alternate screen keeps the normal screen's command lines");
}

/// A single 64 KiB PTY packet can hold 16,384 erases. Count finished records touched,
/// independently of the speed of the machine running the test.
#[test]
fn repeated_erases_visit_only_the_affected_commands() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(9), &colors);
    let history = instance.term.history_size() as i64;
    assert_eq!(history, 6);
    instance.push_finished_command(command_at(history));
    for _ in 0..4096 {
        instance.push_finished_command(command_at(0));
    }
    instance.process(&b"\x1b[2J".repeat(16 * 1024), &colors);
    instance.process(b"\x1b[2J\x1b[H\x1b[2J", &colors);
    assert_eq!(instance.erase_visits, 1, "only the first command reached the viewport");

    instance.push_finished_command(command_at(history + 1));
    instance.process(&b"\x1b[3J".repeat(16 * 1024), &colors);
    assert_eq!(instance.erase_visits, 1 + 4096, "3J shifts the survivor without touching it, the rest have no scrollback");
    assert_eq!(instance.command_start_row(instance.commands.last().unwrap()), Some(1));
    instance.process(b"\x1b[2J\x1b[2J", &colors);
    assert_eq!(instance.erase_visits, 1 + 4096 + 1);
    assert!(instance.marked_commands.is_empty());
    assert_eq!(instance.commands.len(), 4098, "every record is still addressable");
}

/// The `clear` command's own output erases its prompt. Both finishes in one chunk must
/// still address their respective output in terminal_output_to_host.
#[test]
fn a_clear_command_leaves_no_command_decorations() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    let processed = instance.process(concat!(
        "\x1b]633;A\x07$ \x1b]633;B\x07ls\r\n\x1b]633;C\x07out\r\n\x1b]633;D;0\x07",
        "\x1b]633;A\x07$ \x1b]633;B\x07clear\r\n\x1b]633;C\x07\x1b[H\x1b[2J\x1b[3J\x1b]633;D;0\x07",
    ).as_bytes(), &colors);
    assert_eq!(processed.shell_events.iter().filter(|event| matches!(event, ShellEvent::CommandFinished(_))).count(), 2);
    assert_eq!(instance.commands.len(), 2);
    assert_eq!(instance.commands[0].output, "out\r\n");
    assert_eq!(instance.commands[1].output, "\x1b[H\x1b[2J\x1b[3J");
    assert_eq!(instance.finished_output, instance.commands[0].output.len() + instance.commands[1].output.len());
    assert_eq!(instance.commands[1].prompt_line, None);
    assert!(instance.decorated_commands().is_empty(), "{:?}", instance.decorated_commands());
}

/// Without OSC 633 E, both promptInputModel.ts `_sync` and `extractCommandLine`
/// read from B. CSI 3J and xtermTerminal.ts `clearBuffer` move that same row.
#[test]
fn partial_input_follows_its_prompt_when_scrollback_disappears() {
    let colors = dark_colors();
    for clear_buffer in [false, true] {
        let mut instance = small_scrollback_terminal();
        instance.process(b"1\r\n2\r\n3\r\n4\r\n\x1b]633;A\x07$ \x1b]633;B\x07ec", &colors);
        assert!(instance.term.history_size() > 0);
        assert_eq!(instance.prompt_input.value(), "ec");
        let row = if clear_buffer {
            instance.clear();
            0
        } else {
            instance.process(b"\x1b[3J", &colors);
            3
        };
        assert_eq!(instance.term.history_size(), 0);
        assert_eq!((instance.command_row(instance.current.prompt_line), instance.command_row(instance.current.command_line)), (Some(row), Some(row)));
        assert!(instance.process(b"ho ok", &colors).input_changed);
        assert_eq!(instance.prompt_input.value(), "echo ok");
        let processed = instance.process(b"\x1b]633;C\x07\x1b]633;D;0\x07", &colors);
        let [ShellEvent::CommandExecuted(command), ShellEvent::CommandFinished(finished)] = processed.shell_events.as_slice() else {
            panic!("expected execution and finish, got {:?}", processed.shell_events);
        };
        assert_eq!(command.command_line, "echo ok");
        assert_eq!(command.confidence, shell_integration::CONFIDENCE_MEDIUM);
        assert!(!command.is_trusted);
        assert_eq!(finished.command_line, command.command_line);
        assert_eq!(instance.command_row(instance.commands[0].command_line), Some(row));
    }
}

#[test]
fn an_erased_prompt_cannot_lend_confidence_to_a_surviving_command_line() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    let processed = instance.process(b"\x1b]633;A\x07prompt\r\n1\r\n2\r\n3\r\n$ \x1b]633;B\x07who\x1b[3J\x1b]633;C\x07", &colors);
    assert_eq!(instance.current.prompt_line, None);
    assert_eq!(instance.command_row(instance.current.command_line), Some(3));
    let Some(ShellEvent::CommandExecuted(command)) = processed.shell_events.last() else { panic!("missing execution") };
    assert_eq!(command.command_line, "who");
    assert_eq!(command.confidence, shell_integration::CONFIDENCE_LOW);
}

#[test]
fn an_erased_command_start_never_reads_an_unrelated_row_or_loses_the_finish() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(b"\x1b]633;A\x07$ \x1b]633;B\x07old", &colors);
    let erased = instance.process(b"\r\nunrelated\r\n2\r\n3\r\n4\x1b[3J", &colors);
    assert!(erased.input_changed);
    assert_eq!(instance.prompt_input.value(), "old", "the shell can still hold the last observed input");
    assert!(instance.prompt_input.has_pending_input());
    assert_eq!(instance.current.command_line, None);
    instance.process(b"\x1b]633;C\x07output\x1b]633;D;0\x07", &colors);
    assert_eq!(instance.commands.len(), 1);
    assert!(instance.commands[0].command.is_empty());
    assert_eq!(instance.commands[0].output, "output");
    assert!(!instance.prompt_input.has_pending_input());

    instance.process(b"\x1b]633;A\x07$ \x1b]633;B\x07old\x1b[2J\x1b[H\x1b]633;A\x07$ \x1b]633;B\x07new", &colors);
    assert_eq!(instance.prompt_input.value(), "new", "a redrawn prompt can send B again before C or D");
}

/// terminalInstance.ts `_onProcessExit`: after the launch, an exit alert shows with `showExitAlert` unless the last
/// input was Ctrl+D (xtermTerminal.ts `lastInputEvent`).
#[test]
fn a_ctrl_d_exit_shows_no_exit_alert() {
    let launch = ShellLaunchConfig { executable: "/bin/cat".into(), cwd: std::env::temp_dir(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config { scrolling_history: 100, ..Config::default() });
    instance.launched = std::time::Instant::now() - std::time::Duration::from_secs(1);
    instance.input("a");
    assert_eq!((instance.shows_exit_alert(true), instance.shows_exit_alert(false)), (true, false));
    instance.input("\x04");
    assert!(!instance.shows_exit_alert(true), "Ctrl+D ended the process");
    instance.launched = std::time::Instant::now();
    assert!(instance.shows_exit_alert(false), "a failed launch always alerts");
}

#[test]
fn exit_messages_follow_parse_exit_result() {
    let launch = ShellLaunchConfig { executable: "/bin/zsh".into(), args: vec!["-l".into(), "-i".into()], cwd: std::env::temp_dir(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config { scrolling_history: 100, ..Config::default() });
    // A loaded `cargo test` can take longer than ERROR_LAUNCH_THRESHOLD to spawn the login shell.
    instance.launched = std::time::Instant::now();
    assert_eq!(instance.exit_message(0), None);
    assert_eq!(instance.exit_message(1).as_deref(), Some("The terminal process \"/bin/zsh '-l', '-i'\" failed to launch (exit code: 1)."));
    instance.kill();
    assert_eq!(instance.exit_message(2).as_deref(), Some("The terminal process \"/bin/zsh '-l', '-i'\" terminated with exit code: 2."));
}

/// terminalTaskSystem.ts: a task terminal's initial text echoes the command, `writeln` leaves a blank line before the
/// output, and the reuse message's D sequence ends the command the A..C sequences started, with its exit code.
#[test]
fn a_task_terminal_echoes_its_command_and_records_it_as_a_command() {
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), nonce: "n".into(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 60, 6, Config::default());
    let colors = dark_colors();
    let command_line = format!("{};n", shell_integration::serialize_message("echo hi"));
    instance.process(task_initial_text(std::path::Path::new("/w"), Some("Executing task: echo hi"), Some(&command_line)).as_bytes(), &colors);
    instance.process(b"hi\r\n", &colors);
    instance.process(format_message_for_terminal("\x1b]633;D;0\x07Terminal will be reused").as_bytes(), &colors);
    let lines: Vec<String> = (0..4).map(|line| screen_line(&instance, line)).collect();
    assert_eq!(lines, [" *  Executing task: echo hi", "", "hi", " *  Terminal will be reused"]);
    let command = &instance.commands[0];
    assert_eq!((command.command.as_str(), command.exit_code, command.prompt_line, command.is_trusted), ("echo hi", Some(0), Some(0), true));
}

/// 6 lines of scrollback over a screen of 4 by 20 columns: the commands keep `SMALL_OUTPUT_LIMIT` bytes of output.
fn small_scrollback_terminal() -> TerminalInstance {
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
    TerminalInstance::new(1, launch, 20, 4, Config { scrolling_history: 6, ..Config::default() }).0
}

const SMALL_OUTPUT_LIMIT: usize = 10 * 20 * OUTPUT_BYTES_PER_CELL;
const COMMAND_START: &[u8] = b"\x1b]633;A\x07$ \x1b]633;B\x07run\r\n\x1b]633;C\x07";
const COMMAND_END: &[u8] = b"\x1b]633;D;0\x07";

#[test]
fn raising_the_limit_moves_decorations_and_sticky_scroll_below_newly_visible_history() {
    let colors = dark_colors();
    for alternate in [false, true] {
        let mut instance = small_scrollback_terminal();
        // Ghostty already has more rows than the configured six before the first prompt.
        instance.process(&b"\r\n".repeat(15), &colors);
        instance.process(COMMAND_START, &colors);
        instance.process(b"one\r\ntwo\r\nthree\r\n", &colors);
        instance.process(COMMAND_END, &colors);
        assert_eq!(instance.decorated_commands(), [(Some(0), 5, Some(0))]);
        assert_eq!(instance.sticky_scroll(3, &[]).unwrap().start, 5);

        if alternate {
            instance.process(b"\x1b[?1049h", &colors);
        }
        instance.configure(Config { scrolling_history: 12, ..Config::default() });
        if alternate {
            instance.process(b"\x1b[?1049l", &colors);
        }
        assert_eq!(instance.term.history_size(), 12);
        assert_eq!(instance.decorated_commands(), [(Some(0), 11, Some(0))]);
        let sticky = instance.sticky_scroll(3, &[]).unwrap();
        assert_eq!(sticky.start, 11);
        assert_eq!(instance.row_text(sticky.start), "$ run");
        assert_eq!(instance.erase_visits, 0);
    }
}

#[test]
fn restoring_hidden_scrollback_moves_live_markers_without_reviving_a_disposed_prompt() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(b"0\r\n1\r\n", &colors);
    instance.process(COMMAND_START, &colors);
    instance.process(b"3\r\n", &colors);
    instance.process(COMMAND_END, &colors);
    instance.process(b"4\r\n5\r\n6\r\n7\r\n8\r\n\x1b]633;A\x07$ \x1b]633;B\x07run", &colors);
    assert_eq!(instance.command_start_row(&instance.commands[0]), Some(2));
    assert_eq!(instance.command_row(instance.commands[0].end_line), Some(4));
    assert_eq!(instance.command_row(instance.current.command_line), Some(9));
    instance.current_mark = marks::CurrentMark::Line(9);
    instance.navigation_highlight = Some(marks::NavigationHighlight { rows: 8..=9, outline_until: Instant::now() });

    // Ghostty retains all six history rows on a page. Shrinking to three disposes
    // the first command's A and B. A later, smaller cut cannot undo that disposal.
    for scrolling_history in [3, 3, 6, 5, 6] {
        instance.configure(Config { scrolling_history, ..Config::default() });
        assert_eq!(instance.term.history_size(), scrolling_history);
        let row = instance.command_row(instance.current.command_line).expect("live input");
        assert_eq!(row, scrolling_history as i64 + 3);
        assert_eq!(instance.row_text(row), "$ run");
        assert_eq!(instance.current_mark, marks::CurrentMark::Line(row));
        assert_eq!(instance.navigation_highlight.as_ref().map(|highlight| highlight.rows.clone()), Some(row - 1..=row));
        assert_eq!(instance.command_start_row(&instance.commands[0]), None);
        assert_eq!(instance.command_row(instance.commands[0].end_line), Some(scrolling_history as i64 - 2));
        assert_eq!(instance.decorated_commands(), [(None, row, None)]);
        assert_eq!(instance.erase_visits, 0, "the D marker survives every change");
    }
    instance.process(b" now", &colors);
    assert_eq!(instance.prompt_input.value(), "run now");
    instance.clear();
    assert_eq!(instance.command_row(instance.current.command_line), Some(0));
    assert_eq!(instance.row_text(0), "$ run now");
}

/// At the cap, the history length stays at six while A moves from row nine to row five.
/// The prompt and C end up on opposite sides of the erase boundary.
#[test]
fn erases_use_the_rows_left_after_capped_scrollback_evicts_lines() {
    let colors = dark_colors();
    for display in [false, true] {
        let mut instance = small_scrollback_terminal();
        instance.process(&b"\r\n".repeat(9), &colors);
        instance.process(COMMAND_START, &colors);
        instance.process(b"\r\n\r\n\r\n", &colors);
        assert_eq!(instance.term.history_size(), 6);
        assert_eq!(instance.decorated_commands(), [(None, 5, None)]);
        instance.process(COMMAND_END, &colors);
        assert_eq!(instance.commands[0].command, "run");
        assert_eq!(instance.decorated_commands(), [(Some(0), 5, Some(0))]);
        assert_eq!(instance.row_text(5), "$ run");
        instance.process(if display { b"\x1b[2J" } else { b"\x1b[3J" }, &colors);
        let command = &instance.commands[0];
        if display {
            assert_eq!(instance.decorated_commands(), [(Some(0), 5, Some(0))]);
            assert_eq!(instance.command_row(command.end_line), None);
        } else {
            assert!(instance.decorated_commands().is_empty());
            assert_eq!(instance.command_start_row(command), None);
            assert_eq!(instance.command_row(command.executed_line), Some(0));
            assert_eq!(instance.command_row(command.end_line), Some(3));
        }
    }
}

#[test]
fn repeated_evictions_visit_only_commands_losing_their_last_marker() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(9), &colors);
    for _ in 0..128 {
        instance.process(COMMAND_START, &colors);
        instance.process(COMMAND_END, &colors);
    }
    assert_eq!(instance.commands.len(), 128);
    assert_eq!(instance.marked_commands.len(), 10, "one more D than A survives");
    assert_eq!(instance.erase_visits, 118);
    let marks = instance.decorated_commands();
    assert_eq!(marks.len(), 9);
    assert_eq!(marks[0], (Some(119), 0, Some(0)));
    assert_eq!(marks[8], (Some(127), 8, Some(0)));
    instance.process(b"\x1b[3J\x1b[3J", &colors);
    assert_eq!(instance.erase_visits, 124);
    assert_eq!(instance.decorated_commands(), [(Some(125), 0, Some(0)), (Some(126), 1, Some(0)), (Some(127), 2, Some(0))]);
    instance.process(b"\x1b[2J\x1b[2J", &colors);
    assert_eq!(instance.erase_visits, 128);
    assert!(instance.marked_commands.is_empty());
    instance.clear();
    assert!(instance.decorated_commands().is_empty(), "a stale prompt cannot reappear after Clear");
}

#[test]
fn active_input_and_navigation_follow_eviction_before_an_erase() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(9), &colors);
    instance.process(b"\x1b]633;A\x07$ \x1b]633;B\x07run", &colors);
    instance.current_mark = marks::CurrentMark::Line(9);
    instance.navigation_highlight = Some(marks::NavigationHighlight { rows: 8..=9, outline_until: Instant::now() });
    instance.process(b"\r\n\r\n\r\n\r\n\x1b[2J", &colors);
    assert_eq!(instance.current_mark, marks::CurrentMark::Line(5));
    assert_eq!(instance.navigation_highlight.as_ref().map(|highlight| highlight.rows.clone()), Some(4..=5));
    assert_eq!(instance.command_row(instance.current.command_line), Some(5));
    assert_eq!(instance.prompt_input.state(), prompt_input::PromptInputState::Input);
    assert_eq!(instance.prompt_input.value(), "run");
    let processed = instance.process(b"\x1b]633;C\x07", &colors);
    let Some(ShellEvent::CommandExecuted(command)) = processed.shell_events.last() else { panic!("missing execution") };
    assert_eq!(command.command_line, "run");
    instance.process(b"\x1b[3J", &colors);
    assert_eq!(instance.current_mark, marks::CurrentMark::Top);
    assert!(instance.navigation_highlight.is_none());
    assert_eq!(instance.current.command_line, None);
    assert!(instance.decorated_commands().is_empty());
}

#[test]
fn normal_command_rows_follow_a_scroll_before_an_alternate_screen_resize() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(9), &colors);
    instance.process(COMMAND_START, &colors);
    instance.process(COMMAND_END, &colors);
    assert_eq!(instance.decorated_commands(), [(Some(0), 8, Some(0))]);
    instance.process(b"before\r\n\x1b[?1049h", &colors);
    assert!(instance.resize(21, 4));
    instance.process(b"alternate\r\n\x1b[?1049l", &colors);
    assert_eq!(instance.decorated_commands(), [(Some(0), 7, Some(0))]);
    assert_eq!(instance.row_text(7), "$ run");
    assert_eq!(instance.row_text(8), "before");
}

#[test]
fn resizing_and_changing_history_in_vim_keeps_decorations_on_the_prompt_across_switches() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(8), &colors);
    instance.process(COMMAND_START, &colors);
    instance.process(COMMAND_END, &colors);
    instance.process(b"last", &colors);
    assert_eq!(instance.term.history_size(), 6);
    assert_eq!(instance.decorated_commands(), [(Some(0), 8, Some(0))]);

    // At eight rows only two rows remain in history. At four rows all six
    // return to history, where the smaller limit can actually evict two.
    for (height, scrolling_history, history) in [(8, 4, 2), (4, 6, 6), (8, 4, 2), (4, 4, 4), (8, 4, 2)] {
        instance.process(b"\x1b[?1049h", &colors);
        assert!(instance.resize(20, height));
        instance.configure(Config { scrolling_history, ..Config::default() });
        instance.process(b"\x1b[?1049l", &colors);
        assert_eq!(instance.term.history_size(), history);
        let prompt = history as i64 + i64::from(height) - 2;
        assert_eq!(instance.decorated_commands(), [(Some(0), prompt, Some(0))]);
        assert_eq!(instance.row_text(prompt), "$ run");
        assert_eq!(instance.command_row(instance.commands[0].end_line), Some(prompt + 1));
        assert_eq!(instance.erase_visits, 0);
    }
}

#[test]
fn growing_both_dimensions_in_vim_keeps_the_decoration_on_the_prompt() {
    // Limit a retained page without rewrapping any of the test lines. Only
    // growth of the normal screen should move the prompt in the visible buffer.
    for width in [20, 21, 19] {
        let colors = dark_colors();
        let mut instance = small_scrollback_terminal();
        instance.process(&b"\r\n".repeat(8), &colors);
        instance.process(COMMAND_START, &colors);
        instance.process(COMMAND_END, &colors);
        instance.process(b"last", &colors);
        instance.configure(Config { scrolling_history: 4, ..Config::default() });
        assert_eq!(instance.decorated_commands(), [(Some(0), 6, Some(0))]);
        assert_eq!(instance.row_text(6), "$ run");

        instance.process(b"\x1b[?1049h", &colors);
        assert!(instance.resize(width, 8));
        instance.process(b"\x1b[?1049l", &colors);
        let prompt = instance.term.history_size() as i64 + 6;
        assert_eq!(instance.row_text(prompt), "$ run", "width {width}");
        assert_eq!(instance.decorated_commands(), [(Some(0), prompt, Some(0))], "width {width}");
        assert_eq!(instance.command_row(instance.commands[0].end_line), Some(prompt + 1));
        assert_eq!(instance.row_text(prompt + 1), "last");
    }
}

#[test]
fn raising_scrollback_in_vim_rebases_normal_commands_and_navigation_once() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(&b"\r\n".repeat(15), &colors);
    instance.process(COMMAND_START, &colors);
    instance.process(COMMAND_END, &colors);
    instance.process(b"before\r\n\x1b]633;A\x07$ \x1b]633;B\x07vim\r\n\x1b]633;C\x07", &colors);
    assert_eq!(instance.decorated_commands(), [(Some(0), 6, Some(0)), (None, 8, None)]);
    instance.current_mark = marks::CurrentMark::Line(8);
    instance.navigation_highlight = Some(marks::NavigationHighlight { rows: 6..=8, outline_until: Instant::now() });

    // The last normal line evicts one row before the switch. Growing history
    // exposes six earlier rows, even though the active buffer has no scrollback.
    instance.process(b"output\r\n\x1b[?1049hvim", &colors);
    assert!(instance.term.mode().contains(TermMode::ALT_SCREEN));
    instance.configure(Config { scrolling_history: 12, ..Config::default() });
    instance.process(b"\x1b[?1049l", &colors);
    assert_eq!(instance.term.history_size(), 12);
    assert_eq!(instance.decorated_commands(), [(Some(0), 11, Some(0)), (None, 13, None)]);
    assert_eq!(instance.command_row(instance.current.command_line), Some(13));
    assert_eq!(instance.command_row(instance.current.executed_line), Some(14));
    assert_eq!(instance.row_text(11), "$ run");
    assert_eq!(instance.row_text(13), "$ vim");
    assert_eq!(instance.row_text(14), "output");
    assert_eq!(instance.current_mark, marks::CurrentMark::Line(13));
    assert_eq!(instance.navigation_highlight.as_ref().map(|highlight| highlight.rows.clone()), Some(11..=13));
    assert_eq!(instance.erase_visits, 0);
}

#[test]
fn growing_scrollback_after_page_pruning_in_vim_keeps_the_prompt_on_its_text() {
    let colors = dark_colors();
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
    let mut instance = TerminalInstance::new(1, launch, 80, 6, Config::default()).0;
    // Five rows fill the six-line viewport. The command contributes the last
    // newline to reach the limit without pruning a page before the switch.
    instance.process(&b"\r\n".repeat(10_004), &colors);
    instance.process(COMMAND_START, &colors);
    instance.process(COMMAND_END, &colors);
    assert_eq!(instance.term.history_size(), 10_000);
    instance.process(b"\x1b[?1049h", &colors);
    instance.configure(Config { scrolling_history: 1, ..Config::default() });
    instance.configure(Config::default());
    instance.process(b"\x1b[?1049l", &colors);
    let history = instance.term.history_size() as i64;
    assert!(history < 10_000);
    assert_eq!(instance.decorated_commands(), [(Some(0), history + 4, Some(0))]);
    assert_eq!(instance.row_text(history + 4), "$ run");
    assert_eq!(instance.command_row(instance.commands[0].end_line), Some(history + 5));
}

#[test]
fn raising_scrollback_in_vim_cannot_revive_a_prompt_evicted_on_entry() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(COMMAND_START, &colors);
    instance.process(COMMAND_END, &colors);
    instance.process(&b"\r\n".repeat(8), &colors);
    assert_eq!(instance.command_start_row(&instance.commands[0]), Some(0));
    instance.process(b"\r\n\x1b[?1049h", &colors);
    instance.configure(Config { scrolling_history: 12, ..Config::default() });
    instance.process(b"\x1b[?1049l", &colors);
    assert_eq!(instance.term.history_size(), 7);
    assert_eq!(instance.row_text(0), "$ run");
    assert_eq!(instance.command_start_row(&instance.commands[0]), None);
    assert_eq!(instance.command_row(instance.commands[0].end_line), Some(1));
}

/// The commands' outputs together are the end of all that the commands printed, cut at the limit alone.
#[test]
fn the_commands_keep_the_end_of_their_output_up_to_the_limit() {
    let colors = dark_colors();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |end: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % end
    };
    for _ in 0..20 {
        let mut instance = small_scrollback_terminal();
        let mut printed = String::new();
        for finished in 1..=30 {
            instance.process(COMMAND_START, &colors);
            let command_start = printed.len();
            let packets = if random(5) == 0 { 200 } else { random(20) };
            for _ in 0..packets {
                let packet: String = (0..random(12)).map(|_| ["\r\n", "zażółć ", "🙂", "\x1b[31mred\x1b[0m", "\rprogress", "\x1b[2A", "text "][random(7) as usize]).collect();
                instance.process(packet.as_bytes(), &colors);
                printed += &packet;
                let kept = &instance.current.output;
                assert!(printed[command_start..].ends_with(kept.as_str()));
                assert!(kept.len() <= 2 * SMALL_OUTPUT_LIMIT + 1 && kept.len() + 3 >= SMALL_OUTPUT_LIMIT.min(printed.len() - command_start), "{} bytes", kept.len());
            }
            instance.process(COMMAND_END, &colors);
            assert_eq!(instance.commands.len(), finished, "a command stays without its output");
            let kept: String = instance.commands.iter().map(|command| command.output.as_str()).collect();
            assert!(printed.ends_with(&kept));
            assert_eq!(instance.finished_output, kept.len());
            assert!(instance.commands[..instance.trimmed_commands].iter().all(|command| command.output.is_empty()));
            assert!(kept.len() <= SMALL_OUTPUT_LIMIT && kept.len() + 3 >= SMALL_OUTPUT_LIMIT.min(printed.len()), "{} bytes", kept.len());
        }
    }
}

/// The macOS allocator caches the large blocks a process frees: a buffer that each trim gave back and the next output
/// grew again kept 70 MB of them.
#[test]
fn a_running_command_keeps_its_buffer_across_trims() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    let line = b"18 characters long\r\n";
    instance.process(COMMAND_START, &colors);
    for _ in 0..2 * SMALL_OUTPUT_LIMIT / line.len() {
        instance.process(line, &colors);
    }
    let capacity = instance.current.output.capacity();
    let mut trims = 0;
    for _ in 0..1000 {
        let before = instance.current.output.len();
        instance.process(line, &colors);
        trims += usize::from(instance.current.output.len() < before);
        assert_eq!(instance.current.output.capacity(), capacity, "after {trims} trims");
    }
    assert!(trims > 5, "{trims} trims");
    instance.process(COMMAND_END, &colors);
    let output = &instance.commands[0].output;
    assert_eq!(output.capacity(), output.len(), "a finished command gives its spare capacity back");
}

/// terminalCommand.ts `getOutput` reads the lines the buffer still holds: a trimmed output has each of them, with
/// a color change per word.
#[test]
fn a_trimmed_output_has_every_line_of_the_scrollback() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    instance.process(COMMAND_START, &colors);
    for line in 0..500 {
        instance.process(format!("\x1b[32mline\x1b[0m \x1b[38;5;208m{line}\x1b[0m \x1b[1;34mżółw 🙂\x1b[0m\r\n").as_bytes(), &colors);
    }
    instance.process(COMMAND_END, &colors);
    let output = &instance.commands[0].output;
    assert!(!output.contains("m0\x1b"), "the first line is gone");
    assert_eq!(instance.term.history_size(), 6);
    for (row, line) in (-6..3).zip(491..500) {
        assert!(screen_line(&instance, row).starts_with(&format!("line {line}")));
        assert!(output.contains(&format!("m{line}\x1b[0m \x1b[1;34mżółw 🙂")), "line {line} is in the buffer");
    }
}

/// The screen of vim or less is not in the buffer that terminalCommand.ts `getOutput` reads: only what the command
/// prints on the normal screen is kept, so it does not push the earlier commands' output out.
#[test]
fn the_alternate_screen_is_not_kept_as_output() {
    let colors = dark_colors();
    let mut instance = small_scrollback_terminal();
    for packet in [COMMAND_START, b"earlier\r\n", COMMAND_END, COMMAND_START, b"before\r\n", b"\x1b[?1049h"] {
        instance.process(packet, &colors);
    }
    let mut events = Vec::new();
    for frame in 0..1000 {
        events.extend(instance.process(format!("\x1b[Hframe {frame}\r\n~\r\n~").as_bytes(), &colors).shell_events);
    }
    assert_eq!(events.len(), 1000, "the extension host still hears every packet");
    instance.process(b"\x1b[?1049lafter\r\n", &colors);
    instance.process(COMMAND_END, &colors);
    let outputs: Vec<&str> = instance.commands.iter().map(|command| command.output.as_str()).collect();
    assert_eq!(outputs, ["earlier\r\n", "before\r\n\x1b[?1049h\x1b[?1049lafter\r\n"]);
}

/// terminalStatusList.ts `primary`: the most severe status, a later one winning a tie unless only the earlier has an icon.
#[test]
fn the_primary_status_is_the_most_severe() {
    let launch = ShellLaunchConfig { extension_pty: true, cwd: std::env::temp_dir(), ..Default::default() };
    let (mut instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config::default());
    let status = |id, severity, icon| TerminalStatus { id, severity, icon, tooltip: None };
    instance.add_status(status("a", 1, Some("check")));
    instance.add_status(status("b", 1, None));
    assert_eq!(instance.primary_status().map(|status| status.id), Some("a"));
    instance.add_status(status("c", 3, Some("error")));
    assert_eq!(instance.primary_status().map(|status| status.id), Some("c"));
    instance.add_status(status("a", 3, Some("warning")));
    assert_eq!(instance.primary_status().map(|status| status.id), Some("a"));
    instance.remove_status("a");
    assert_eq!(instance.statuses.iter().map(|status| status.id).collect::<Vec<_>>(), ["b", "c"]);
}

/// terminalEnvironment.test.ts `escapeNonWindowsPath`: expanding characters are dropped and a quote in the name does
/// not end the quoting, so a file name cannot run a second command.
#[test]
fn paths_are_quoted_for_the_shell_that_reads_them() {
    assert_eq!(escape_non_windows_path("/a/b c.py", Some("zsh")), "'/a/b c.py'");
    assert_eq!(escape_non_windows_path("/a/x'; touch p; '.py", Some("zsh")), "'/a/x'\\'' touch p '\\''.py'");
    assert_eq!(escape_non_windows_path("/a/it's \"q\"", Some("bash")), "$'/a/it\\'s \"q\"'");
    assert_eq!(escape_non_windows_path("/a/$(id)`id`", None), "'/a/(id)id'");
    assert_eq!(escape_non_windows_path("/a/it's", Some("fish")), "'/a/it\\'s'");
    assert_eq!(escape_non_windows_path("/a/it's", Some("pwsh")), "'/a/it''s'");
    assert_eq!(escape_non_windows_path("/a\\b", Some("zsh")), "'/a\\\\b'");
}

#[test]
fn a_power_shell_terminal_runs_a_path_with_its_call_operator() {
    let launch = ShellLaunchConfig { executable: "/usr/local/bin/pwsh".into(), cwd: std::env::temp_dir(), extension_pty: true, ..Default::default() };
    let (instance, _receiver) = TerminalInstance::new(1, launch, 20, 3, Config::default());
    assert_eq!(instance.prepare_path_for_shell("/a/b c.ps1"), "& '/a/b c.ps1'");
    assert_eq!(instance.prepare_path_for_shell("/a/b\u{7}.ps1"), "'/a/b.ps1'");
}

/// terminalClipboard.ts `shouldPasteTerminalText`.
#[test]
fn multi_line_pastes_follow_the_paste_warning() {
    let auto = serde_json::json!("auto");
    assert_eq!(check_paste("ls", false, &auto), PasteCheck::Paste("ls".into()));
    assert_eq!(check_paste("rm -rf ~\n", false, &auto), PasteCheck::Paste("rm -rf ~".into()), "a trailing newline does not run the command");
    assert_eq!(check_paste("a\r\n  ", false, &auto), PasteCheck::Paste("a".into()));
    assert_eq!(check_paste("a\nb", true, &auto), PasteCheck::Paste("a\nb".into()), "a bracketed paste does not ask");
    assert_eq!(check_paste("a\r\nb", false, &auto), PasteCheck::Ask { count: 2, preview: vec!["a".into(), "b".into()] });
    assert_eq!(check_paste("a\nb\r", false, &auto), PasteCheck::Ask { count: 2, preview: vec!["a".into(), "b\r".into()] }, "a CR goes only with its LF");
    assert_eq!(check_paste("a\n", true, &serde_json::json!("always")), PasteCheck::Ask { count: 2, preview: vec!["a".into(), "".into()] });
    assert_eq!(check_paste("a\nb", false, &serde_json::json!("never")), PasteCheck::Paste("a\nb".into()));
    assert_eq!(check_paste("a\nb", false, &serde_json::json!(false)), PasteCheck::Paste("a\nb".into()), "legacy false is never");
    assert_eq!(check_paste("a\nb", true, &serde_json::json!(true)), PasteCheck::Paste("a\nb".into()), "legacy true is auto");
    assert_eq!(check_paste("a\nb", true, &serde_json::json!("other")), PasteCheck::Paste("a\nb".into()), "an invalid value is auto");
    assert_eq!(check_paste("a\n\u{85}", false, &auto), PasteCheck::Ask { count: 2, preview: vec!["a".into(), "\u{85}".into()] }, "JavaScript's trim keeps U+0085");
    assert_eq!(check_paste("a\n\u{feff}", false, &auto), PasteCheck::Paste("a".into()), "JavaScript's trim drops U+FEFF");
    let emoji: String = "😀".repeat(20);
    assert_eq!(paste_prompt(2, &[emoji, "b".into()]).1, format!("Preview:\n{}…\nb", "😀".repeat(15)), "the cut counts UTF-16 units");
    assert_eq!(paste_prompt(1, &[format!("a{}", "😀".repeat(20))]).1, format!("Preview:\na{}\u{fffd}…", "😀".repeat(14)), "a cut pair keeps its high surrogate");
    let lines: Vec<String> = ["1234567890123456789012345678901", "b", "c", "d"].map(String::from).into();
    assert_eq!(check_paste("1\r\n2\n3\n4\n5", false, &auto), PasteCheck::Ask { count: 5, preview: vec!["1".into(), "2".into(), "3".into()] }, "the preview is the first three lines");
    assert_eq!(one_line("a\r\nb\nc\rd\r\n"), "abc\rd", "`text.replace(/\\r?\\n/g, '')`");
    assert_eq!(
        paste_prompt(4, &lines[..3]),
        ("Are you sure you want to paste 4 lines of text into the terminal?".into(), "Preview:\n123456789012345678901234567890…\nb\nc\n…".into())
    );
}

#[cfg(unix)]
#[test]
fn localized_exit_reorders_arguments_without_changing_shell_input() {
    let _pack = crate::nls::test_pack::set(json!({
        "vs/workbench/contrib/terminal/browser/terminalInstance": {
            "launchFailed.exitCodeAndCommandLine": "Kod {1}, polecenie {0}",
            "terminated.exitCodeAndCommandLine": "Kod {1}, polecenie {0}"
        }
    }));
    let script = r#"IFS= read -r line && [ "$line" = 'Kill Terminal {1} ż' ] && exit 17; exit 1"#;
    let (mut instance, receiver) = TerminalInstance::new(1, shell(script, ""), 80, 5, Config::default());
    instance.send_text("Kill Terminal {1} ż", true);
    run_to_exit(&mut instance, receiver, &dark_colors());
    assert_eq!(instance.exit_code, Some(Some(17)));
    assert_eq!(instance.exit_message(17), Some(format!("Kod 17, polecenie /bin/sh '-c', '{script}'")));
}

/// The tab of a terminal read "/usr/bin/bash" on Linux, where the process's name is its first argument.
#[cfg(not(windows))]
#[test]
fn the_process_title_is_the_executables_name() {
    assert_eq!(["/usr/bin/bash", "bash", "-bash", "npm run dev", "/opt/my app/run"].map(process_name), ["bash", "bash", "-bash", "npm", "run"]);
    let (mut instance, _receiver) = TerminalInstance::new(1, shell("sleep 5; true", ""), 20, 5, Config::default());
    for _ in 0..50 {
        instance.refresh_process();
        if instance.cwd.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!instance.process_title.is_empty() && !instance.process_title.contains('/'), "{}", instance.process_title);
}

/// node-pty unixTerminal.ts `process` falls back to the launch file when the foreground process is gone.
#[cfg(target_os = "linux")]
#[test]
fn the_launch_file_supplies_the_title_when_the_foreground_process_is_gone() {
    let (mut instance, receiver) = TerminalInstance::new(1, shell("exit 0", ""), 20, 5, Config::default());
    let mut receiver = receiver.expect("the shell spawned");
    assert_eq!(read_until_exit(&mut receiver).1, Some(0));
    // The title poll can run before the workbench handles the queued exit.
    instance.process_title = "python".into();
    instance.shell_type = Some("python");
    assert!(instance.refresh_process());
    assert_eq!(instance.process_title, "sh");
    assert_eq!(instance.shell_type, Some("sh"));
}
