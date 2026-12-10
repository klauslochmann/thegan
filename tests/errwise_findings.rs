//! End-to-end reproductions of findings of the errwise review of 2026-12-10
//! (see `thegan-errwise-review/verification.md`). Each test asserts the
//! *correct* behaviour, so it fails while the defect exists.
//!
//! The binary talks to a fake OpenRouter endpoint on 127.0.0.1, with a
//! cleared environment and a temporary HOME.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How the fake model answers.
#[derive(Clone, Copy)]
enum Model {
    /// Accept the connection, never answer: a stuck request.
    Stall,
    /// Stream 200 lines of text, slowly.
    Chatty,
}

fn fake_model(model: Model) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { break };
            match model {
                Model::Stall => held.push(conn),
                Model::Chatty => {
                    std::thread::spawn(move || {
                        let mut buf = [0u8; 65536];
                        let _ = conn.read(&mut buf);
                        let _ = conn.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                        );
                        for i in 0..200 {
                            let event = format!(
                                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"line {i}\\n\"}}}}]}}\n\n"
                            );
                            if conn.write_all(event.as_bytes()).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        let _ = conn.write_all(
                            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                        );
                    });
                }
            }
        }
    });
    url
}

fn home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("thegan-errwise-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn thegan(url: &str, home: &PathBuf, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_thegan"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("OPENROUTER_API_KEY", "x")
        .env("THEGAN_OPENROUTER_URL", url)
        .current_dir(home);
    cmd
}

fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// F18: stdout write errors are ignored while streaming, and the next
/// `print!` panics. `thegan -p … | head -n 2` crashes with "failed printing
/// to stdout: Broken pipe" (exit 101 in debug, SIGABRT in release, where
/// `panic = "abort"`), instead of stopping cleanly.
#[test]
fn errwise_f18_closed_stdout_does_not_panic() {
    let mut failures = Vec::new();
    for (mode, args) in [("print", vec!["-p", "hi"]), ("cli", vec![])] {
        let url = fake_model(Model::Chatty);
        let dir = home(&format!("f18-{mode}"));
        let mut child = thegan(&url, &dir, &args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if mode == "cli" {
            stdin.write_all(b"hi\n").unwrap();
        }
        // Like `| head -n 2`: read two lines, then close the pipe.
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        for _ in 0..2 {
            line.clear();
            out.read_line(&mut line).unwrap();
        }
        drop(out);
        drop(stdin);
        let status = wait_for_exit(&mut child, Duration::from_secs(20));
        let _ = child.kill();
        let mut err = String::new();
        let _ = child.stderr.take().unwrap().read_to_string(&mut err);
        let _ = std::fs::remove_dir_all(&dir);
        if err.contains("panicked") {
            failures.push(format!("{mode} mode panicked (status {status:?}):\n{err}"));
        }
    }
    assert!(failures.is_empty(), "closed stdout:\n{}", failures.join("\n"));
}

/// F25: headless mode promises that "a second [Ctrl-C] gives up on the
/// process", but every SIGINT only sets the same flag again. With a request
/// that hangs, two Ctrl-Cs leave the process running.
#[test]
fn errwise_f25_second_ctrl_c_exits_headless_mode() {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGINT: i32 = 2;
    let url = fake_model(Model::Stall);
    let dir = home("f25");
    let mut child = thegan(&url, &dir, &["-p", "hi"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    for _ in 0..2 {
        unsafe { kill(child.id() as i32, SIGINT) };
        std::thread::sleep(Duration::from_millis(500));
    }
    let status = wait_for_exit(&mut child, Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.is_some(), "still running 5 s after a second Ctrl-C");
}
