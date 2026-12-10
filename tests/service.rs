//! End-to-end checks of the running `--serve` process against a mock that
//! plays both the Bot API and the model provider. Everything is configured
//! through the child's environment, so the tests do not race each other.
#![cfg(all(unix, feature = "chat"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "123:SECRET-TOKEN";

#[derive(Default)]
struct Mock {
    /// Updates not yet confirmed by an offset: (id, text).
    updates: Mutex<Vec<(i64, String)>>,
    /// Delay before a `getUpdates` answer goes out: a slow link.
    latency: Duration,
    /// Drop `getUpdates` connections without answering.
    hang_up: bool,
    /// Never answer the model call, so the turn stays in flight.
    hang_model: bool,
    polls: AtomicUsize,
    /// Texts of `sendMessage` / `editMessageText`.
    sent: Mutex<Vec<String>>,
    /// Raw bodies of the model requests.
    model: Mutex<Vec<String>>,
}

fn handle(mock: &Mock, stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let path = request.split_whitespace().nth(1).unwrap_or_default();

    let (kind, answer) = if path.starts_with("/model") {
        mock.model
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&body).into_owned());
        if mock.hang_model {
            std::thread::sleep(Duration::from_secs(60));
        }
        let chunk = serde_json::json!({"choices": [
            {"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}
        ]});
        (
            "text/event-stream",
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
    } else if path.ends_with("/getUpdates") {
        mock.polls.fetch_add(1, Ordering::SeqCst);
        if mock.hang_up {
            return Ok(());
        }
        let offset = json["offset"].as_i64().unwrap_or(0);
        let mut result = Vec::new();
        // `-1` is the startup lookup for the newest update: answer "none".
        if offset >= 0 {
            let until = Instant::now() + Duration::from_secs(30);
            while result.is_empty() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
                result = mock
                    .updates
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| *id >= offset)
                    .map(|(id, text)| {
                        let date = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs();
                        serde_json::json!({"update_id": id, "message":
                            {"chat": {"id": 7}, "date": date, "text": text}})
                    })
                    .collect();
            }
            std::thread::sleep(mock.latency);
        }
        (
            "application/json",
            serde_json::json!({"ok": true, "result": result}).to_string(),
        )
    } else {
        if let Some(text) = json["text"].as_str() {
            mock.sent.lock().unwrap().push(text.to_string());
        }
        (
            "application/json",
            r#"{"ok":true,"result":{"message_id":1}}"#.to_string(),
        )
    };
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    )
}

struct Service {
    child: Child,
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
}

impl Service {
    fn start(tag: &str, mock: Arc<Mock>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mock = mock.clone();
                std::thread::spawn(move || handle(&mock, stream));
            }
        });
        let dir = std::env::temp_dir().join(format!("thegan-e2e-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let env = vec![
            ("HOME", dir.display().to_string()),
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("TELEGRAM_TOKEN", TOKEN.to_string()),
            ("THEGAN_CHAT", "7".to_string()),
            ("OPENROUTER_API_KEY", "test-key".to_string()),
            ("THEGAN_API_BASE", base.clone()),
            ("THEGAN_OPENROUTER_URL", format!("{base}/model")),
            ("THEGAN_UTILITY_MODEL", String::new()),
            ("THEGAN_MEMORY", "off".to_string()),
            ("THEGAN_BOOT_NOTICE", "off".to_string()),
            ("THEGAN_SOCKET", dir.join("s.sock").display().to_string()),
        ];
        let log = std::fs::File::create(dir.join("log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_thegan"))
            .arg("--serve")
            .env_clear()
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        Service { child, dir, env }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The poll loop wakes once a second while a turn runs. That must not discard
/// a `getUpdates` answer which takes longer than that to arrive.
#[test]
fn stop_gets_through_on_a_slow_link() {
    let mock = Arc::new(Mock {
        latency: Duration::from_millis(1500),
        hang_model: true,
        ..Mock::default()
    });
    mock.updates.lock().unwrap().push((1, "work".to_string()));
    let _service = Service::start("stop", mock.clone());
    wait_for("the turn to start", || {
        !mock.model.lock().unwrap().is_empty()
    });
    mock.updates.lock().unwrap().push((2, "/stop".to_string()));
    wait_for("/stop to be honoured", || {
        mock.sent.lock().unwrap().iter().any(|t| t.starts_with('⏹'))
    });
}

#[test]
fn send_delivers_every_line() {
    let mock = Arc::new(Mock::default());
    let service = Service::start("send", mock.clone());
    wait_for("the socket", || service.dir.join("s.sock").exists());
    let status = Command::new(env!("CARGO_BIN_EXE_thegan"))
        .args(["--send", "first line\n\nlast line"])
        .env_clear()
        .envs(service.env.iter().map(|(k, v)| (*k, v.as_str())))
        .status()
        .unwrap();
    assert!(status.success());
    wait_for("the model call", || !mock.model.lock().unwrap().is_empty());
    let request = mock.model.lock().unwrap()[0].clone();
    assert!(request.contains(r"first line\n\nlast line"), "{request}");
}

/// `reqwest` errors print the URL, and the Bot API URL carries the token.
#[test]
fn a_failed_poll_never_logs_the_bot_token() {
    let mock = Arc::new(Mock {
        hang_up: true,
        ..Mock::default()
    });
    let service = Service::start("token", mock.clone());
    wait_for("a failed poll", || service.log().contains("poll failed"));
    assert!(!service.log().contains(TOKEN), "{}", service.log());
}
