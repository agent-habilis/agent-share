//! A plain Chrome `DevTools` Protocol client for the browser cells.
//!
//! No helper tool sits between the runner and Chrome. [`launch`] starts
//! Chrome for Testing with `--remote-debugging-port=0`, reads the port Chrome
//! chose from `DevToolsActivePort` in its profile, and keeps one `WebSocket`
//! to the page. A window is named by a *folder key*, a plain string: two peers
//! in one cell are two windows with two keys, and each has its own profile, so
//! no `IndexedDB` is shared between them.
//!
//! The shape follows the `habilis-network` task runner (`tasks/src/util/cdp`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::proc::Res;

/// How long one CDP call can take before the runner gives up on it.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// One open window: the Chrome process, its profile, and its page socket.
struct Window {
    /// `None` for a window made over a test socket.
    chrome: Option<Child>,
    profile: Option<PathBuf>,
    socket: Socket,
    next_id: u64,
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(chrome) = &mut self.chrome {
            let _ = chrome.kill();
            let _ = chrome.wait();
        }
        if let Some(profile) = &self.profile {
            let _ = fs::remove_dir_all(profile);
        }
    }
}

impl Window {
    /// Send one command and wait for its reply, skipping events.
    fn call(&mut self, method: &str, params: &serde_json::Value) -> Res<serde_json::Value> {
        self.next_id += 1;
        let id = self.next_id;
        let request = serde_json::json!({ "id": id, "method": method, "params": params });
        self.socket
            .send(Message::text(request.to_string()))
            .map_err(|error| format!("sending {method}: {error}"))?;
        loop {
            let message = self
                .socket
                .read()
                .map_err(|error| format!("reading the reply to {method}: {error}"))?;
            let Message::Text(text) = message else {
                continue;
            };
            let reply: serde_json::Value = serde_json::from_str(text.as_str())
                .map_err(|error| format!("a CDP message that is not JSON ({error}): {text}"))?;
            if reply.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(format!("{method} failed: {error}").into());
            }
            return Ok(reply.get("result").cloned().unwrap_or_default());
        }
    }
}

/// Open windows by folder key. A runner has one thread driving a browser at a
/// time, so one lock around the map is enough.
static WINDOWS: Mutex<BTreeMap<String, Window>> = Mutex::new(BTreeMap::new());

fn windows() -> MutexGuard<'static, BTreeMap<String, Window>> {
    WINDOWS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Start a headless Chrome on `url` and keep it under `folder`.
///
/// Returns the pid and the profile marker, which the caller records so a hard
/// kill of the runner still gets the window reaped on the next run.
pub(crate) fn launch(folder: &str, url: &str) -> Res<(u32, String)> {
    static LAUNCHES: AtomicU32 = AtomicU32::new(0);
    let binary = chrome_binary()?;
    let profile = env::temp_dir().join(format!(
        "agent-share-cdp-{}-{}",
        process::id(),
        LAUNCHES.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&profile)
        .map_err(|error| format!("could not create the Chrome profile: {error}"))?;
    let marker = format!("--user-data-dir={}", profile.display());
    let mut command = Command::new(&binary);
    // A Linux CI runner cannot grant the user-namespace sandbox.
    if cfg!(target_os = "linux") {
        command.arg("--no-sandbox");
    }
    let mut chrome = command
        .args([
            "--headless=new",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--no-default-browser-check",
            // Never ask the OS keychain for Chrome's storage key: on macOS
            // that is a password dialog in front of the user mid-run.
            "--use-mock-keychain",
            "--password-store=basic",
            // Chrome hides its host IP behind a `.local` name that it resolves
            // with multicast, which fails in an agent session. Two peer
            // connections in one tab then never connect.
            "--disable-features=WebRtcHideLocalIpsWithMdns",
            // Chrome 159 hides `document.modelContext` (WebMCP) behind this
            // feature; the `webmcp-*` rows read it.
            "--enable-features=WebMCP",
        ])
        .arg(&marker)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", binary.display()))?;
    let pid = chrome.id();
    let connected = devtools_port(&profile, &mut chrome).and_then(|port| {
        let socket = open_socket(&page_socket_url(port)?)?;
        Ok(socket)
    });
    let socket = match connected {
        Ok(socket) => socket,
        Err(error) => {
            let _ = chrome.kill();
            let _ = chrome.wait();
            let _ = fs::remove_dir_all(&profile);
            return Err(error);
        }
    };
    let window = Window {
        chrome: Some(chrome),
        profile: Some(profile),
        socket,
        next_id: 0,
    };
    windows().insert(folder.to_owned(), window);
    Ok((pid, marker))
}

/// Run one CDP command in the window `folder` names.
pub(crate) fn call(
    folder: &str,
    method: &str,
    params: &serde_json::Value,
) -> Res<serde_json::Value> {
    let mut windows = windows();
    let window = windows
        .get_mut(folder)
        .ok_or_else(|| format!("no window for {folder}"))?;
    window.call(method, params)
}

/// Evaluate `expression` in the page, awaiting a promise, and return the
/// string it gives.
pub(crate) fn evaluate(folder: &str, expression: &str) -> Res<String> {
    let params = serde_json::json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": true,
    });
    let reply = call(folder, "Runtime.evaluate", &params)?;
    if let Some(details) = reply.get("exceptionDetails") {
        return Err(format!("the page threw while evaluating: {details}").into());
    }
    Ok(reply
        .pointer("/result/value")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned())
}

/// Wait until `selector` matches in the window `folder` names.
pub(crate) fn wait_for(folder: &str, selector: &str, timeout: Duration) -> Res<()> {
    let condition = format!(
        "!!document.querySelector({})",
        serde_json::Value::from(selector)
    );
    wait_until(folder, &condition, selector, timeout)
}

/// Wait until the page has left `about:blank` and finished loading. Chrome
/// opens the window on `about:blank` and navigates a moment later, and an
/// `about:blank` page already has a `body`: a cell that ran then would find no
/// element, no storage and no `modelContext`.
pub(crate) fn wait_loaded(folder: &str, timeout: Duration) -> Res<()> {
    wait_until(
        folder,
        "document.readyState === 'complete' && location.href !== 'about:blank'",
        "a loaded page",
        timeout,
    )
}

fn wait_until(folder: &str, condition: &str, what: &str, timeout: Duration) -> Res<()> {
    let expression = format!("String({condition})");
    let deadline = Instant::now() + timeout;
    loop {
        if evaluate(folder, &expression)? == "true" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("no {what} after {} s", timeout.as_secs()).into());
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Close the window `folder` names. Does nothing for an unknown key.
pub(crate) fn quit(folder: &str) {
    drop(windows().remove(folder));
}

/// The version Chrome reports, such as `127.0.6533.88`.
pub(crate) fn chrome_version() -> Option<String> {
    let binary = chrome_binary().ok()?;
    let output = Command::new(binary).arg("--version").output().ok()?;
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .last()
        .map(str::to_owned)
}

/// The Chrome for Testing binary: `CHROME_FOR_TESTING` if set, else the stable
/// build of the day it was first needed, downloaded into
/// `target/chrome-for-testing`. Delete that folder to take a newer one.
pub(crate) fn chrome_binary() -> Result<PathBuf, String> {
    if let Some(binary) = env::var_os("CHROME_FOR_TESTING") {
        return Ok(PathBuf::from(binary));
    }
    let platform = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => "mac-arm64",
        ("macos", _) => "mac-x64",
        ("linux", _) => "linux64",
        (os, arch) => return Err(format!("no Chrome for Testing build for {os}/{arch}")),
    };
    let root = crate::util::repo_root().join("target/chrome-for-testing");
    let binary = root.join(match platform {
        "linux64" => "chrome-linux64/chrome".to_owned(),
        mac => format!(
            "chrome-{mac}/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
        ),
    });
    if binary.exists() {
        return Ok(binary);
    }
    download_chrome(platform, &root, &binary)?;
    Ok(binary)
}

/// Fetch the stable Chrome for Testing for `platform` into `root`.
fn download_chrome(platform: &str, root: &Path, binary: &Path) -> Result<(), String> {
    let curl = |args: &[&str]| {
        Command::new("curl")
            .args(["--fail", "--silent", "--show-error", "--location"])
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())
    };
    let index = curl(&["https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json"])
        .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
        .ok_or("could not look up Chrome for Testing")?;
    let url = index
        .pointer("/channels/Stable/downloads/chrome")
        .and_then(serde_json::Value::as_array)
        .and_then(|builds| {
            builds.iter().find(|build| {
                build.get("platform").and_then(serde_json::Value::as_str) == Some(platform)
            })
        })
        .and_then(|build| build.get("url").and_then(serde_json::Value::as_str))
        .ok_or_else(|| format!("no Chrome for Testing download for {platform}"))?;
    fs::create_dir_all(root)
        .map_err(|error| format!("could not create {}: {error}", root.display()))?;
    // Per-process names, then one rename into place: two runners on one
    // checkout can download at once, and the loser finds the winner's copy.
    let zip = root.join(format!("chrome.{}.zip", process::id()));
    let unpack = root.join(format!(".unpack-{}", process::id()));
    let fetched = curl(&["--output", &zip.display().to_string(), url]).is_some();
    let unpacked = fetched
        && Command::new("unzip")
            .args(["-q", "-o"])
            .arg(&zip)
            .arg("-d")
            .arg(&unpack)
            .status()
            .is_ok_and(|status| status.success());
    if unpacked {
        let folder = format!("chrome-{platform}");
        if !binary.exists() {
            let _ = fs::remove_dir_all(root.join(&folder));
        }
        let _ = fs::rename(unpack.join(&folder), root.join(&folder));
    }
    let _ = fs::remove_file(&zip);
    let _ = fs::remove_dir_all(&unpack);
    if binary.exists() {
        Ok(())
    } else {
        Err(format!("could not download Chrome for Testing from {url}"))
    }
}

/// The port Chrome chose, from the first line of `DevToolsActivePort`.
fn devtools_port(profile: &Path, chrome: &mut Child) -> Res<u16> {
    // A cold first launch on a loaded machine can take a while.
    let deadline = Instant::now() + Duration::from_mins(1);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = chrome.try_wait() {
            return Err(format!("Chrome exited at launch: {status}").into());
        }
        if let Some(port) = fs::read_to_string(profile.join("DevToolsActivePort"))
            .ok()
            .and_then(|file| file.lines().next()?.trim().parse().ok())
        {
            return Ok(port);
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("Chrome never opened its debugging port".into())
}

/// The page's `WebSocket`, with a read timeout so a hung page cannot block
/// the run.
fn open_socket(url: &str) -> Res<Socket> {
    let (socket, _) = tungstenite::connect(url)
        .map_err(|error| format!("could not open the page's CDP socket: {error}"))?;
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        let _ = stream.set_read_timeout(Some(CALL_TIMEOUT));
    }
    Ok(socket)
}

/// The page target's `WebSocket` URL. Chrome writes `DevToolsActivePort`
/// before its page target exists, so the target list is read until a page
/// shows.
fn page_socket_url(port: u16) -> Res<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let target = http_get(port, "/json/list")
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .and_then(|targets| {
                targets
                    .as_array()?
                    .iter()
                    .find(|target| {
                        target.get("type").and_then(serde_json::Value::as_str) == Some("page")
                    })?
                    .get("webSocketDebuggerUrl")?
                    .as_str()
                    .map(str::to_owned)
            });
        if let Some(url) = target {
            return Ok(url);
        }
        if Instant::now() >= deadline {
            return Err("Chrome listed no page target".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// The body of `GET path` on Chrome's debugging port, or `None`.
fn http_get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    // Chrome keeps the socket open after the body: read to `Content-Length`,
    // not to the end of the stream.
    let mut reply = Vec::new();
    let mut chunk = [0_u8; 4096];
    let (head_end, length) = loop {
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        reply.extend_from_slice(&chunk[..read]);
        if let Some(position) = reply.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&reply[..position]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))?
                .trim()
                .parse::<usize>()
                .ok()?;
            break (position + 4, length);
        }
    };
    while reply.len() < head_end + length {
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        reply.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(reply[head_end..head_end + length].to_vec()).ok()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use super::{
        Socket, Window, call, evaluate, http_get, open_socket, quit, wait_for, wait_loaded, windows,
    };

    /// A window over a socket that a thread serves: for each request it sends
    /// the events in `events` first, then the reply `answer` builds.
    fn served(
        events: Vec<serde_json::Value>,
        answer: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> Socket {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let port = listener.local_addr().expect("its address").port();
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("a client");
            let mut socket = tungstenite::accept(stream).expect("a handshake");
            while let Ok(message) = socket.read() {
                let Ok(text) = message.into_text() else {
                    return;
                };
                let request: serde_json::Value =
                    serde_json::from_str(text.as_str()).expect("a JSON request");
                for event in &events {
                    let _ = socket.send(tungstenite::Message::text(event.to_string()));
                }
                let mut reply = answer(&request);
                reply["id"] = request["id"].clone();
                let _ = socket.send(tungstenite::Message::text(reply.to_string()));
            }
        });
        let (socket, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}")).expect("connect");
        socket
    }

    fn register(key: &str, socket: Socket) {
        windows().insert(
            key.to_owned(),
            Window {
                chrome: None,
                profile: None,
                socket,
                next_id: 0,
            },
        );
    }

    #[test]
    fn a_reply_is_found_among_events() {
        let events = vec![serde_json::json!({ "method": "Log.entryAdded", "params": {} })];
        register(
            "events",
            served(events, |_| serde_json::json!({ "result": { "ok": true } })),
        );
        let reply = call("events", "Page.reload", &serde_json::json!({})).expect("a reply");
        assert_eq!(reply["ok"], true);
        quit("events");
    }

    #[test]
    fn an_error_reply_is_an_error() {
        register(
            "error",
            served(
                vec![],
                |_| serde_json::json!({ "error": { "code": -32000 } }),
            ),
        );
        let error = call("error", "Page.reload", &serde_json::json!({})).expect_err("an error");
        assert!(error.to_string().contains("Page.reload failed"), "{error}");
        quit("error");
    }

    #[test]
    fn evaluate_awaits_and_reads_the_string_value() {
        register(
            "evaluate",
            served(vec![], |request| {
                assert_eq!(request["method"], "Runtime.evaluate");
                assert_eq!(request["params"]["awaitPromise"], true);
                assert_eq!(request["params"]["returnByValue"], true);
                serde_json::json!({ "result": { "result": { "type": "string", "value": "hello" } } })
            }),
        );
        assert_eq!(evaluate("evaluate", "'hello'").expect("a value"), "hello");
        quit("evaluate");
    }

    #[test]
    fn a_page_exception_is_an_error() {
        register(
            "throws",
            served(
                vec![],
                |_| serde_json::json!({ "result": { "exceptionDetails": { "text": "boom" } } }),
            ),
        );
        let error = evaluate("throws", "x").expect_err("an exception");
        assert!(error.to_string().contains("boom"), "{error}");
        quit("throws");
    }

    #[test]
    fn wait_for_returns_when_the_selector_matches_and_times_out_when_it_never_does() {
        register(
            "match",
            served(
                vec![],
                |_| serde_json::json!({ "result": { "result": { "value": "true" } } }),
            ),
        );
        wait_for("match", "body", Duration::from_secs(2)).expect("a match");
        quit("match");

        register(
            "never",
            served(
                vec![],
                |_| serde_json::json!({ "result": { "result": { "value": "false" } } }),
            ),
        );
        let error = wait_for("never", "#gone", Duration::from_millis(300)).expect_err("a timeout");
        assert!(error.to_string().contains("#gone"), "{error}");
        quit("never");
    }

    /// Chrome ignores `Connection: close` and keeps the socket open after it
    /// has sent the body.
    #[test]
    fn http_get_returns_the_body_of_a_server_that_keeps_the_socket_open() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let port = listener.local_addr().expect("its address").port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a client");
            // The client can send the request in more than one segment, so
            // read to the blank line, not once.
            let mut request = Vec::new();
            let mut chunk = [0_u8; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut chunk).expect("a request");
                assert!(read > 0, "the client closed before the blank line");
                request.extend_from_slice(&chunk[..read]);
            }
            let request = String::from_utf8_lossy(&request);
            // Chrome builds the page's socket URL from this header: without
            // the port the URL has none.
            assert!(
                request.contains(&format!("Host: 127.0.0.1:{port}\r\n")),
                "{request}"
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length:7\r\n\r\n[\"ok\"]\n")
                .expect("the reply");
            thread::sleep(Duration::from_secs(10));
        });
        let body = http_get(port, "/json/list").expect("a body");
        assert_eq!(body, "[\"ok\"]\n");
    }

    #[test]
    fn open_socket_connects_to_a_plain_ws_url() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let port = listener.local_addr().expect("its address").port();
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("a client");
            let _socket = tungstenite::accept(stream).expect("a handshake");
            thread::sleep(Duration::from_secs(2));
        });
        open_socket(&format!("ws://localhost:{port}/devtools/page/x")).expect("a socket");
    }

    #[test]
    fn wait_loaded_asks_for_a_page_that_left_about_blank() {
        register(
            "blank",
            served(vec![], |request| {
                let expression = request["params"]["expression"].as_str().unwrap_or_default();
                let loaded = expression.contains("location.href !== 'about:blank'")
                    && expression.contains("readyState === 'complete'");
                serde_json::json!({ "result": { "result": { "value": loaded.to_string() } } })
            }),
        );
        wait_loaded("blank", Duration::from_secs(2)).expect("a loaded page");
        quit("blank");
    }

    #[test]
    fn an_unknown_window_is_an_error() {
        let error = call("nowhere", "Page.reload", &serde_json::json!({})).expect_err("no window");
        assert!(
            error.to_string().contains("no window for nowhere"),
            "{error}"
        );
    }
}
