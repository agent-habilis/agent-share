//! End-to-end subprocess test for `agent-share serve` / `agent-share`: a real
//! tree is served over a loopback swarm through the shipped binary, and the
//! consumer redeems the ticket with `--no-mount` — proving the CLI wiring,
//! ticket round-trip, manifest fetch, tree build, and the loopback NFS bridge
//! bind all work through the actual process, without touching the OS mount
//! table (that needs privileges CI does not have).
//!
//! The byte-exact protocol details (framing, ranged reads, bad secret) are
//! covered in-process in `src/mount/`; `real_mount_round_trip` below does the
//! actual OS mount and is `#[ignore]`d — run it by hand.

#[cfg(unix)]
use std::io::Read as _;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use self::common::{CONNECT_TIMEOUT, LOOPBACK_SWARM_ID, POLL, test_cmd};

mod common;

/// A spawned `agent-share` child killed when the test ends (or panics).
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_file(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("path has a parent")).expect("create parent");
    std::fs::write(path, contents).expect("write file");
}

/// Spawn a `Command` with stdout piped, streaming each line onto a channel via a
/// reader thread (so the caller never blocks the child's stdout buffer).
fn spawn_piped(mut cmd: Command) -> (ChildGuard, Receiver<String>) {
    let mut child = cmd
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to spawn agent-share process");
    let stdout = child.stdout.take().expect("child stdout handle");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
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
    (ChildGuard(child), rx)
}

/// Wait (up to `CONNECT_TIMEOUT`) for a stdout line containing `needle`.
fn recv_line_containing(rx: &Receiver<String>, needle: &str) -> Option<String> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    while Instant::now() < deadline {
        match rx.recv_timeout(POLL) {
            Ok(line) if line.contains(needle) => return Some(line),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

/// Serve `root` over a loopback swarm and return the producer guard plus the
/// mount ticket parsed from its stdout.
fn spawn_producer(root: &Path, swarm: &str) -> (ChildGuard, String) {
    let mut producer_cmd = test_cmd();
    producer_cmd.args([
        "serve",
        root.to_str().expect("utf-8 path"),
        "--swarm",
        swarm,
        "--output",
        "json",
    ]);
    let (producer, producer_rx) = spawn_piped(producer_cmd);
    // json mode prints the bare `agent-share <ticket> <mountpoint-hint>` command;
    // the ticket is its second word.
    let ticket_line = recv_line_containing(&producer_rx, "agent-share")
        .expect("producer never printed a mount command");
    let ticket = ticket_line
        .split_whitespace()
        .nth(1)
        .expect("mount line missing ticket token")
        .to_string();
    (producer, ticket)
}

#[test]
fn serves_a_ticket_and_the_bridge_binds() {
    // A loopback swarm id — it carries loopback lookups (no mDNS/DHT/relay),
    // so everything stays on this host.
    let src = tempfile::Builder::new()
        .prefix("agent-share-it-src-")
        .tempdir()
        .expect("temp dir");
    let root = src.path().join("dataset");
    write_file(&root.join("readme.md"), b"# mounted");
    write_file(&root.join("data/blob.bin"), &vec![7u8; 10_000]);

    let (_producer, ticket) = spawn_producer(&root, LOOPBACK_SWARM_ID);
    assert!(
        !ticket.is_empty() && ticket.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "ticket token must be bare ASCII Base58, got: {ticket}"
    );

    // Consumer with --no-mount: redeems the ticket, fetches the manifest,
    // builds the tree, binds the NFS bridge, and prints the OS mount command
    // (json mode: the bare command) — everything except the privileged step.
    // The CLI arg is the parent target; the real mount dir is agent-share-…/.
    let target = tempfile::Builder::new()
        .prefix("agent-share-it-mnt-")
        .tempdir()
        .expect("temp dir");
    let mut consumer_cmd = test_cmd();
    consumer_cmd.args([
        &ticket,
        target.path().to_str().expect("utf-8 mount target"),
        "--no-mount",
        "--output",
        "json",
    ]);
    let (_consumer, consumer_rx) = spawn_piped(consumer_cmd);
    let command_line = recv_line_containing(&consumer_rx, "port=")
        .expect("consumer never printed the OS mount command");
    assert!(
        command_line.contains("127.0.0.1:/"),
        "expected an NFS mount command, got: {command_line}"
    );
    assert!(
        command_line.contains(target.path().to_str().unwrap())
            && command_line.contains("agent-share-"),
        "mount command names the agent-share child under the target, got: {command_line}"
    );
}

/// The full thing: serve, actually mount through the OS NFS client, read a
/// file byte-for-byte, verify writes fail, unmount. Needs a real mount
/// permission, so it never runs in CI — run it by hand:
/// `cargo test --test mount -- --ignored`
#[test]
#[ignore = "performs a real OS mount; run manually"]
fn real_mount_round_trip() {
    let src = tempfile::Builder::new()
        .prefix("agent-share-it-src-")
        .tempdir()
        .expect("temp dir");
    let root = src.path().join("dataset");
    write_file(&root.join("hello.txt"), b"hello from the other side");

    let (_producer, ticket) = spawn_producer(&root, LOOPBACK_SWARM_ID);

    let target = tempfile::Builder::new()
        .prefix("agent-share-it-mnt-")
        .tempdir()
        .expect("temp dir");
    let mut consumer_cmd = test_cmd();
    consumer_cmd.args([&ticket, target.path().to_str().expect("utf-8 mount target")]);
    let (_consumer, consumer_rx) = spawn_piped(consumer_cmd);
    recv_line_containing(&consumer_rx, "Mounted").expect("consumer never reported Mounted");

    let mountpoint = std::fs::read_dir(target.path())
        .expect("read target")
        .map(|entry| entry.expect("dir entry").path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("agent-share-"))
        })
        .expect("consumer created agent-share-* under target");

    let mounted_file = mountpoint.join("hello.txt");
    assert_eq!(
        std::fs::read(&mounted_file).expect("read through the mount"),
        b"hello from the other side"
    );
    assert!(
        std::fs::write(mountpoint.join("new.txt"), b"nope").is_err(),
        "the mount must be read-only"
    );

    // Unmount before the guards kill the processes, so the tempdir can drop.
    let _ = Command::new("umount")
        .arg(&mountpoint)
        .output()
        .expect("run umount");
}

/// A second signal comes while the unmount hangs: the process must end and leave no mount. A dead
/// NFS mount hangs each program that reads the folder. It needs a real OS mount: run it by hand.
#[cfg(unix)]
#[test]
#[ignore = "performs a real OS mount; run manually"]
fn a_second_signal_during_the_unmount_leaves_no_mount() {
    let ended = end_by_a_second_signal(&[("umount", HANGS_UNLESS_FORCED)]);
    assert!(!ended.still_mounted, "the mount is still in the table");
}

/// The normal unmount falls back to `diskutil`, so the forced one must do so too.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "performs a real OS mount; run manually"]
fn a_hung_unmount_falls_back_to_diskutil_when_the_forced_umount_fails() {
    let ended = end_by_a_second_signal(&[("umount", HANGS_OR_FAILS_WHEN_FORCED)]);
    assert!(!ended.still_mounted, "the mount is still in the table");
}

#[cfg(unix)]
#[test]
#[ignore = "performs a real OS mount; run manually"]
fn a_hung_mount_table_gets_the_advice_how_to_remove_the_mount() {
    let ended = end_by_a_second_signal(&[
        ("umount", HANGS_UNLESS_FORCED),
        ("mount", HANGS_AS_A_LISTING),
    ]);
    ended.assert_advice();
}

/// The worst case: each program that a forced stop runs hangs.
#[cfg(unix)]
#[test]
#[ignore = "performs a real OS mount; run manually"]
fn a_hung_unmount_and_mount_table_do_not_hold_the_end() {
    let ended = end_by_a_second_signal(&[("umount", HANGS), ("mount", HANGS_AS_A_LISTING)]);
    assert!(
        ended.after < Duration::from_secs(4),
        "the end took {:?}",
        ended.after
    );
    ended.assert_advice();
}

#[cfg(unix)]
const HANGS: &str = "await Bun.sleep(30_000);";

#[cfg(unix)]
const HANGS_UNLESS_FORCED: &str = r#"const args = process.argv.slice(2);
if (args[0] !== "-f") await Bun.sleep(30_000);
else process.exit(Bun.spawnSync(["/sbin/umount", ...args]).exitCode);"#;

#[cfg(target_os = "macos")]
const HANGS_OR_FAILS_WHEN_FORCED: &str = r#"const args = process.argv.slice(2);
if (args[0] !== "-f") await Bun.sleep(30_000);
else process.exit(1);"#;

#[cfg(unix)]
const HANGS_AS_A_LISTING: &str = r#"const args = process.argv.slice(2);
if (args.length === 0) await Bun.sleep(30_000);
else process.exit(Bun.spawnSync(["/sbin/mount", ...args]).exitCode);"#;

/// Scripts that stand in for system programs, ahead of them in `PATH`. The drop ends each one that
/// still runs.
#[cfg(unix)]
struct Stubs(tempfile::TempDir);

#[cfg(unix)]
impl Stubs {
    fn new(scripts: &[(&str, &str)]) -> Self {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::Builder::new()
            .prefix("agent-share-force-bin-")
            .tempdir()
            .expect("temp dir");
        for (name, body) in scripts {
            let script = dir.path().join(name);
            write_file(&script, format!("#!/usr/bin/env bun\n{body}\n").as_bytes());
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        Self(dir)
    }

    fn path(&self) -> String {
        format!(
            "{}:{}",
            self.0.path().display(),
            std::env::var("PATH").expect("PATH")
        )
    }
}

#[cfg(unix)]
impl Drop for Stubs {
    fn drop(&mut self) {
        let _ = Command::new("pkill").arg("-f").arg(self.0.path()).output();
    }
}

/// What a consumer left behind after its second signal.
#[cfg(unix)]
struct Ended {
    stderr: String,
    /// From the second signal to the end of the process.
    after: Duration,
    still_mounted: bool,
}

#[cfg(unix)]
impl Ended {
    fn assert_advice(&self) {
        assert!(
            self.stderr.contains("remove it with: umount -f"),
            "no advice how to remove the mount: {}",
            self.stderr
        );
    }
}

/// Mounts with the `scripts` in place, then sends 2 signals while the first unmount hangs. The
/// consumer must end with 130.
#[cfg(unix)]
fn end_by_a_second_signal(scripts: &[(&str, &str)]) -> Ended {
    let src = tempfile::Builder::new()
        .prefix("agent-share-force-src-")
        .tempdir()
        .expect("temp dir");
    let root = src.path().join("dataset");
    write_file(&root.join("hello.txt"), b"hello");
    let (_producer, ticket) = spawn_producer(&root, LOOPBACK_SWARM_ID);
    let stubs = Stubs::new(scripts);
    let target = tempfile::Builder::new()
        .prefix("agent-share-force-mnt-")
        .tempdir()
        .expect("temp dir");
    let mut consumer_cmd = test_cmd();
    consumer_cmd
        .args([&ticket, target.path().to_str().expect("utf-8 mount target")])
        .env("PATH", stubs.path())
        .stderr(Stdio::piped());
    let (mut consumer, consumer_rx) = spawn_piped(consumer_cmd);
    recv_line_containing(&consumer_rx, "Mounted").expect("consumer never reported Mounted");
    let mountpoint = std::fs::read_dir(target.path())
        .expect("read target")
        .map(|entry| entry.expect("dir entry").path())
        .next()
        .expect("a mount folder");
    let mountpoint = mountpoint
        .parent()
        .expect("parent")
        .canonicalize()
        .expect("resolve")
        .join(mountpoint.file_name().expect("name"));
    let _cleanup = ForcedUnmount(mountpoint.clone());

    interrupt(consumer.0.id());
    thread::sleep(Duration::from_secs(1));
    let second = Instant::now();
    interrupt(consumer.0.id());

    let status = exit_within(&mut consumer, Duration::from_secs(10))
        .expect("the consumer did not end after the second signal");
    let after = second.elapsed();
    assert_eq!(status.code(), Some(130), "got {status}");
    let table = Command::new("mount").output().expect("run mount");
    let still_mounted =
        String::from_utf8_lossy(&table.stdout).contains(&format!(" on {} ", mountpoint.display()));
    let mut stderr = String::new();
    consumer
        .0
        .stderr
        .take()
        .expect("child stderr handle")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    Ended {
        stderr,
        after,
        still_mounted,
    }
}

/// Removes the mount of a test that failed.
struct ForcedUnmount(std::path::PathBuf);

impl Drop for ForcedUnmount {
    fn drop(&mut self) {
        let _ = Command::new("/sbin/umount").arg("-f").arg(&self.0).output();
    }
}

fn exit_within(child: &mut ChildGuard, within: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.0.try_wait() {
            return Some(status);
        }
        thread::sleep(POLL);
    }
    None
}

fn interrupt(pid: u32) {
    let status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -INT failed");
}
