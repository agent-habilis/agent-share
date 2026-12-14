//! The signals that stop `serve` and the consumer, and the mount that a forced stop must not leave.

use std::ffi::OsStr;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::oneshot;

/// Resolves at the first signal.
pub(super) type Stop = oneshot::Receiver<()>;

/// The longest that a forced stop waits for the unmount programs, all together.
const FORCED_UNMOUNT_LIMIT: Duration = Duration::from_secs(2);

/// The longest that a forced stop then waits for the mount table.
const MOUNT_TABLE_LIMIT: Duration = Duration::from_secs(1);

/// The mount of this process, from before the mount command until the unmount.
static MOUNTED: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(super) fn set_mounted(mountpoint: Option<&Path>) {
    *MOUNTED.lock().unwrap_or_else(PoisonError::into_inner) = mountpoint.map(Path::to_path_buf);
}

/// The number of `SIGHUP`. It starts a leave, but it never forces the end: 1 close of a terminal
/// can deliver it 2 times.
const HANGUP: i32 = 1;

/// Listens from this call on. The first signal resolves the returned [`Stop`], and the program
/// leaves. A second one that is not a hangup ends the process: tokio keeps the default action off,
/// so without this a leave that hangs cannot be stopped from outside.
pub(super) fn listen() -> io::Result<Stop> {
    let mut signals = Signals::register()?;
    let (first, heard) = oneshot::channel();
    tokio::spawn(async move {
        signals.next().await;
        // The receiver is gone only when the program ends on its own.
        let _ = first.send(());
        let code = loop {
            let number = signals.next().await;
            if number != HANGUP {
                break 128 + number;
            }
        };
        force_unmount().await;
        std::process::exit(code);
    });
    Ok(heard)
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    /// `None` when the parent ignores `SIGHUP`, as `nohup` does.
    hangup: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl Signals {
    fn register() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: if hangup_is_ignored() {
                None
            } else {
                Some(signal(SignalKind::hangup())?)
            },
        })
    }

    /// The number of the next signal.
    async fn next(&mut self) -> i32 {
        let hangup = async {
            match self.hangup.as_mut() {
                Some(listener) => listener.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = self.interrupt.recv() => libc::SIGINT,
            _ = self.terminate.recv() => libc::SIGTERM,
            _ = hangup => libc::SIGHUP,
        }
    }
}

#[cfg(unix)]
#[expect(unsafe_code, reason = "libc::sigaction is an FFI call")]
fn hangup_is_ignored() -> bool {
    // SAFETY: a null new action makes `sigaction` only write the present one into `present`,
    // which is a plain C struct that is valid when zeroed.
    unsafe {
        let mut present: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut present) == 0
            && present.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(not(unix))]
struct Signals;

#[cfg(not(unix))]
impl Signals {
    fn register() -> io::Result<Self> {
        Ok(Self)
    }

    async fn next(&mut self) -> i32 {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
        2
    }
}

/// A dead NFS mount hangs each program that reads the folder, so a forced stop removes the mount
/// first, and says how to do it by hand when the system does not. The programs are those of the
/// normal unmount, each in its forced form.
async fn force_unmount() {
    let mounted = MOUNTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(mountpoint) = mounted else {
        return;
    };
    // The mount table below tells the result, also when the limit ends the programs.
    let _ = tokio::time::timeout(FORCED_UNMOUNT_LIMIT, unmount_by_force(&mountpoint)).await;
    if may_be_mounted(&mountpoint).await {
        // The terminal can be gone already, so a failed write is not a fault.
        let _ = writeln!(
            io::stderr(),
            "{} can still be mounted; remove it with: umount -f {}",
            mountpoint.display(),
            super::shell_word(&mountpoint.display().to_string())
        );
    }
}

async fn unmount_by_force(mountpoint: &Path) {
    let path = mountpoint.as_os_str();
    let unmounted = succeed("umount", &["-f".as_ref(), path]).await;
    if unmounted.is_none() && cfg!(target_os = "macos") {
        succeed("diskutil", &["unmount".as_ref(), "force".as_ref(), path]).await;
    }
}

/// The output of a program that succeeds. A drop ends the program.
async fn succeed(program: &str, args: &[&OsStr]) -> Option<Output> {
    let mut command = Command::new(program);
    command.args(args).kill_on_drop(true);
    command
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
}

/// Whether the mount table lists `mountpoint`, or does not answer. Only the parent is resolved,
/// because a look into a dead mount hangs.
async fn may_be_mounted(mountpoint: &Path) -> bool {
    let resolved = mountpoint
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(mountpoint.file_name())
        .map_or_else(
            || mountpoint.to_path_buf(),
            |(parent, name)| parent.join(name),
        );
    let needle = format!(" on {} ", resolved.display());
    tokio::time::timeout(MOUNT_TABLE_LIMIT, succeed("mount", &[]))
        .await
        .ok()
        .flatten()
        .is_none_or(|table| String::from_utf8_lossy(&table.stdout).contains(&needle))
}
