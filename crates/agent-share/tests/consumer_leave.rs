//! A consumer that stops on Ctrl-C says goodbye on the mesh.
//!
//! Without the goodbye the producer keeps counting the consumer as present
//! until a silence timeout expires, so its `Peers` line lies for that long. The
//! assertion is on that line: it has to drop back to zero well inside the
//! timeout, which only a `Left` announcement can make happen.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use self::common::{CONNECT_TIMEOUT, LOOPBACK_SWARM_ID, POLL, test_cmd};

mod common;

/// Far less than the mesh's silence timeout, and far more than a `Left` needs
/// to cross loopback.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(10);

/// A spawned `agent-share` child killed when the test ends (or panics).
struct ChildGuard(Child);

impl ChildGuard {
    /// Ctrl-C, not a kill: the graceful path is the one under test.
    fn interrupt(&self) {
        self.signal("-INT");
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([name, &self.0.id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill {name} failed");
    }

    fn exit_status_within(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.0.try_wait() {
                return Some(status);
            }
            thread::sleep(POLL);
        }
        None
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Both streams into one channel: the mount command is on stdout, the `Peers`
/// line on stderr.
fn spawn_piped(mut cmd: Command) -> (ChildGuard, Receiver<String>) {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn agent-share process");
    let (tx, rx) = mpsc::channel();
    forward_lines(
        child.stdout.take().expect("child stdout handle"),
        tx.clone(),
    );
    forward_lines(child.stderr.take().expect("child stderr handle"), tx);
    (ChildGuard(child), rx)
}

fn forward_lines(stream: impl std::io::Read + Send + 'static, tx: mpsc::Sender<String>) {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            match line {
                Ok(text) => {
                    if tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}

fn recv_line_within(rx: &Receiver<String>, needle: &str, within: Duration) -> Option<String> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        match rx.recv_timeout(POLL) {
            Ok(line) if line.contains(needle) => return Some(line),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

/// Human output on purpose: the `Peers` line is only printed there.
fn spawn_producer(root: &Path) -> (ChildGuard, Receiver<String>, String) {
    let mut cmd = test_cmd();
    cmd.args([
        "serve",
        root.to_str().expect("utf-8 path"),
        "--swarm",
        LOOPBACK_SWARM_ID,
    ]);
    let (producer, rx) = spawn_piped(cmd);
    let line = recv_line_within(&rx, "Mount", CONNECT_TIMEOUT)
        .expect("producer never printed a mount command");
    let ticket = line
        .split_whitespace()
        .skip_while(|word| *word != "agent-share")
        .nth(1)
        .expect("mount line missing ticket token")
        .to_string();
    (producer, rx, ticket)
}

#[test]
fn a_consumer_leaves_the_mesh_on_ctrl_c() {
    a_consumer_leaves_the_mesh_on("-INT");
}

/// `kill` with no signal name, and a service manager, send this one.
#[cfg(unix)]
#[test]
fn a_consumer_leaves_the_mesh_on_sigterm() {
    a_consumer_leaves_the_mesh_on("-TERM");
}

fn a_consumer_leaves_the_mesh_on(signal: &str) {
    let dir = tempfile::Builder::new()
        .prefix("agent-share-leave-")
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# goodbye").expect("write file");

    let (_producer, producer_rx, ticket) = spawn_producer(&root);

    let target = dir.path().join("mnt");
    let mut consumer_cmd = test_cmd();
    consumer_cmd.args([
        &ticket,
        target.to_str().expect("utf-8 mount target"),
        "--no-mount",
        "--output",
        "json",
    ]);
    let (consumer, consumer_rx) = spawn_piped(consumer_cmd);
    recv_line_within(&consumer_rx, "port=", CONNECT_TIMEOUT)
        .expect("consumer never printed the OS mount command");
    recv_line_within(&producer_rx, "1 on mesh", CONNECT_TIMEOUT)
        .expect("the producer never saw the consumer join the mesh");

    consumer.signal(signal);

    assert!(
        recv_line_within(&producer_rx, "0 on mesh", GOODBYE_TIMEOUT).is_some(),
        "the producer still counted the consumer {GOODBYE_TIMEOUT:?} after {signal}: no Left was sent"
    );
}

/// A Ctrl-C while the consumer still waits for the manifest. With the origin
/// gone that wait lasts up to the discovery deadline, and before the fix the
/// Ctrl-C took the default action there and killed the process.
#[test]
fn a_consumer_stops_cleanly_on_a_ctrl_c_during_startup() {
    let dir = tempfile::Builder::new()
        .prefix("agent-share-early-stop-")
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# gone").expect("write file");

    let (producer, _producer_rx, ticket) = spawn_producer(&root);
    // A dead origin keeps the consumer in its manifest fetch.
    drop(producer);

    let target = dir.path().join("mnt");
    let mut consumer_cmd = test_cmd();
    consumer_cmd
        .args([
            &ticket,
            target.to_str().expect("utf-8 mount target"),
            "--no-mount",
        ])
        .env("AGENT_SHARE_DISCOVERY_DEADLINE_SECS", "30");
    // The receiver stays alive, so the child never writes into a closed pipe.
    let (mut consumer, _consumer_rx) = spawn_piped(consumer_cmd);
    thread::sleep(Duration::from_secs(2));

    consumer.interrupt();

    let status = consumer
        .exit_status_within(Duration::from_secs(20))
        .expect("the consumer did not exit after its Ctrl-C");
    assert!(
        status.success(),
        "a Ctrl-C during startup must stop the consumer cleanly, got {status}"
    );
}

/// The mount line is printed before the mesh join, so a Ctrl-C right after it
/// lands in the join.
#[test]
fn serve_stops_cleanly_on_a_ctrl_c_during_the_mesh_join() {
    let dir = tempfile::Builder::new()
        .prefix("agent-share-serve-stop-")
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# early").expect("write file");

    let (mut producer, _producer_rx, _ticket) = spawn_producer(&root);

    producer.interrupt();

    let status = producer
        .exit_status_within(Duration::from_secs(20))
        .expect("serve did not exit after its Ctrl-C");
    assert!(
        status.success(),
        "a Ctrl-C during the mesh join must stop serve cleanly, got {status}"
    );
}

/// Far less than the time a leave takes at the least: the mesh waits 500 ms for its `Left`.
const SECOND_CTRL_C_AFTER: Duration = Duration::from_millis(100);

#[test]
fn a_second_ctrl_c_ends_serve_while_it_leaves() {
    let dir = tempfile::Builder::new()
        .prefix("agent-share-twice-")
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# twice").expect("write file");

    let (mut producer, _producer_rx, _ticket) = spawn_producer(&root);
    // Past the mesh join, so that the first Ctrl-C starts the leave at once.
    thread::sleep(Duration::from_secs(3));

    producer.interrupt();
    thread::sleep(SECOND_CTRL_C_AFTER);
    producer.interrupt();

    let status = producer
        .exit_status_within(Duration::from_secs(20))
        .expect("serve did not exit after its second Ctrl-C");
    assert_eq!(
        status.code(),
        Some(130),
        "a second Ctrl-C must end serve at once, got {status}"
    );
}

/// A serve that is past its mesh join, with its folder.
fn serving(prefix: &str) -> (tempfile::TempDir, ChildGuard, Receiver<String>) {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# signal").expect("write file");
    let (producer, lines, _ticket) = spawn_producer(&root);
    thread::sleep(Duration::from_secs(3));
    (dir, producer, lines)
}

fn serve_stops_cleanly_on(signal: &str) {
    let (_dir, mut producer, _lines) = serving("agent-share-signal-");

    producer.signal(signal);

    let status = producer
        .exit_status_within(Duration::from_secs(20))
        .expect("serve did not exit after the signal");
    assert!(
        status.success(),
        "{signal} must end serve with a leave, got {status}"
    );
}

#[cfg(unix)]
#[test]
fn serve_stops_cleanly_on_sigterm() {
    serve_stops_cleanly_on("-TERM");
}

/// A closed terminal sends this one.
#[cfg(unix)]
#[test]
fn serve_stops_cleanly_on_sighup() {
    serve_stops_cleanly_on("-HUP");
}

/// `nohup` ignores `SIGHUP` for its child, and a listener would take that away.
#[cfg(unix)]
#[test]
fn a_hangup_does_not_stop_a_serve_under_nohup() {
    let dir = tempfile::Builder::new()
        .prefix("agent-share-nohup-")
        .tempdir()
        .expect("temp dir");
    let root = dir.path().join("share");
    std::fs::create_dir_all(&root).expect("create share dir");
    std::fs::write(root.join("readme.md"), b"# nohup").expect("write file");
    let plain = test_cmd();
    let mut cmd = Command::new("nohup");
    cmd.arg(plain.get_program()).args(plain.get_args()).args([
        "serve",
        root.to_str().expect("utf-8 path"),
        "--swarm",
        LOOPBACK_SWARM_ID,
    ]);
    for (key, value) in plain.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    let (mut producer, lines) = spawn_piped(cmd);
    recv_line_within(&lines, "Mount", CONNECT_TIMEOUT).expect("no mount command");
    thread::sleep(Duration::from_secs(3));

    producer.signal("-HUP");

    assert!(
        producer
            .exit_status_within(Duration::from_secs(3))
            .is_none(),
        "a hangup stopped a serve that nohup started"
    );
}
