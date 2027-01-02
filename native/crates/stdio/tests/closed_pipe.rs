#[macro_use(eprintln, println)]
extern crate stdio;

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

const READY: &str = "ready to print";

/// The child of the test below: prints once its parent has closed the other end of both pipes.
#[test]
#[ignore = "runs as the child process of printing_to_a_closed_pipe_keeps_the_process_running"]
fn child_prints_after_its_reader_is_gone() {
    println!("{READY}");
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
    eprintln!("nobody reads {}", "stderr");
    println!("nobody reads {}", "stdout");
    // Leaves before the test harness reports to the closed stdout.
    std::process::exit(0);
}

/// A process goes on after its launcher closes the pipes of stdout and stderr.
#[test]
fn printing_to_a_closed_pipe_keeps_the_process_running() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_prints_after_its_reader_is_gone", "--ignored", "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains(READY) {
        line.clear();
        assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "the child ended before it was ready");
    }
    drop(stdout);
    drop(child.stderr.take());
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}");
}
