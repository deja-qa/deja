//! iOS simulator lock preflight (DEJA-89).
//!
//! A warm iOS driver pooled in `deja daemon` keeps its simulator's lock while idle. Before a new
//! iOS driver is created, this module checks the lock: when an idle daemon holds it, the daemon is
//! asked to release that device; otherwise the caller gets an error naming the holder and what to
//! do, instead of a bare "simulator busy" once the run is already under way.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use deja_driver_ios::{
    IosDriverError, SimulatorLockHolder, acquire_simulator_lock_in_dir,
    read_simulator_lock_holder_in_dir,
};

use tokio_util::sync::CancellationToken;

use crate::commands::manifest::posix_single_quote;
use crate::daemon::daemon_dir_from_lock_owner;
use crate::daemon::pool::ReleaseIdleOutcome;
use crate::driver_factory::DriverFactoryError;

/// How long to wait for the simulator lock to become free after a daemon released the device.
const LOCK_FREE_WAIT: Duration = Duration::from_secs(5);
const LOCK_FREE_POLL: Duration = Duration::from_millis(50);

/// Why a daemon could not be asked to release a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseError {
    /// The caller cancelled while the request was pending.
    Cancelled,
    /// The daemon could not be reached or answered with an error.
    Failed(String),
    /// The daemon now serving the recorded directory is not the process that holds the lock.
    NotHolder,
}

/// Outcome of asking a daemon to release a device.
pub type ReleaseResult = Result<ReleaseIdleOutcome, ReleaseError>;

/// Checks `<locks_dir>/<udid>.lock` and, when an idle daemon holds it, asks that daemon to release
/// the device through `release` (given the daemon directory and the recorded holder PID, which
/// `release` must match against the daemon it reaches), then waits for the lock.
///
/// Returns `Ok(())` when the simulator is free (or the check itself cannot run, in which case the
/// driver reports any real problem later), [`DriverFactoryError::Cancelled`] when `cancel` fires,
/// and otherwise `Err` with an actionable message naming who keeps the simulator.
pub async fn preflight_simulator_lock_with<F, Fut>(
    locks_dir: &Path,
    udid: &str,
    cancel: &CancellationToken,
    release: F,
) -> Result<(), DriverFactoryError>
where
    F: FnOnce(PathBuf, u32) -> Fut,
    Fut: Future<Output = ReleaseResult>,
{
    if lock_is_free(locks_dir, udid) {
        return Ok(());
    }
    let holder = read_simulator_lock_holder_in_dir(locks_dir, udid);
    let daemon = holder
        .as_ref()
        .filter(|h| h.pid != std::process::id())
        .and_then(|h| {
            h.owner
                .as_deref()
                .and_then(daemon_dir_from_lock_owner)
                .map(|dir| (dir, h.pid))
        });

    let Some((daemon_dir, holder_pid)) = daemon else {
        return Err(busy_error(udid, holder.as_ref(), None));
    };

    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DriverFactoryError::Cancelled),
        outcome = release(daemon_dir.clone(), holder_pid) => outcome,
    };
    match outcome {
        Ok(ReleaseIdleOutcome::Released | ReleaseIdleOutcome::NotPooled) => {
            if wait_for_lock_free(locks_dir, udid, cancel).await? {
                Ok(())
            } else {
                Err(busy_error(
                    udid,
                    holder.as_ref(),
                    Some(DaemonState::DidNotRelease(&daemon_dir)),
                ))
            }
        }
        Ok(ReleaseIdleOutcome::Busy) => Err(busy_error(
            udid,
            holder.as_ref(),
            Some(DaemonState::Leased(&daemon_dir)),
        )),
        Err(ReleaseError::Cancelled) => Err(DriverFactoryError::Cancelled),
        // A different daemon now serves that directory: never ask it to release or tell the user
        // to stop it, since it does not own this simulator.
        Err(ReleaseError::NotHolder) => Err(DriverFactoryError::Runtime(format!(
            "iOS simulator {udid} is locked by another Déjà process (pid {holder_pid}) that is not the daemon now running in its recorded directory; wait for it to finish or use a different simulator"
        ))),
        Err(ReleaseError::Failed(_)) => Err(busy_error(
            udid,
            holder.as_ref(),
            Some(DaemonState::Unreachable(&daemon_dir)),
        )),
    }
}

/// [`preflight_simulator_lock_with`] in the default simulator locks directory, releasing through
/// the holder daemon's socket.
#[cfg(unix)]
pub async fn preflight_simulator_lock(
    udid: &str,
    cancel: &CancellationToken,
) -> Result<(), DriverFactoryError> {
    let Ok(locks_dir) = deja_driver_ios::resolve_simulator_locks_dir() else {
        return Ok(());
    };
    preflight_simulator_lock_with(
        &locks_dir,
        udid,
        cancel,
        |daemon_dir, holder_pid| async move {
            let paths = crate::daemon::paths::DaemonPaths::from_dir(daemon_dir)
                .map_err(|err| ReleaseError::Failed(err.to_string()))?;
            let client = crate::daemon::client::DaemonClient::connect(&paths)
                .await
                .map_err(|err| ReleaseError::Failed(err.to_string()))?;
            if client.metadata().pid != holder_pid {
                return Err(ReleaseError::NotHolder);
            }
            client
                .release_idle_device("ios", udid, cancel)
                .await
                .map_err(|err| match err {
                    deja_flow::DriverError::Cancelled => ReleaseError::Cancelled,
                    other => ReleaseError::Failed(other.to_string()),
                })
        },
    )
    .await
}

/// Non-Unix builds have no daemon; only the holder message applies.
#[cfg(not(unix))]
pub async fn preflight_simulator_lock(
    udid: &str,
    cancel: &CancellationToken,
) -> Result<(), DriverFactoryError> {
    let Ok(locks_dir) = deja_driver_ios::resolve_simulator_locks_dir() else {
        return Ok(());
    };
    preflight_simulator_lock_with(&locks_dir, udid, cancel, |_, _| async {
        Err(ReleaseError::Failed(
            "no daemon support on this platform".to_string(),
        ))
    })
    .await
}

fn lock_is_free(locks_dir: &Path, udid: &str) -> bool {
    match acquire_simulator_lock_in_dir(locks_dir, udid) {
        Ok(guard) => {
            drop(guard);
            true
        }
        Err(IosDriverError::SimulatorBusy { .. }) => false,
        // Invalid UDIDs or unreadable lock dirs are reported by the driver itself.
        Err(_) => true,
    }
}

async fn wait_for_lock_free(
    locks_dir: &Path,
    udid: &str,
    cancel: &CancellationToken,
) -> Result<bool, DriverFactoryError> {
    let deadline = tokio::time::Instant::now() + LOCK_FREE_WAIT;
    loop {
        if lock_is_free(locks_dir, udid) {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DriverFactoryError::Cancelled),
            _ = tokio::time::sleep(LOCK_FREE_POLL) => {}
        }
    }
}

enum DaemonState<'a> {
    Leased(&'a Path),
    DidNotRelease(&'a Path),
    Unreachable(&'a Path),
}

fn busy_error(
    udid: &str,
    holder: Option<&SimulatorLockHolder>,
    daemon: Option<DaemonState<'_>>,
) -> DriverFactoryError {
    let pid = holder.map_or_else(|| "unknown".to_string(), |h| h.pid.to_string());
    let quoted = |dir: &Path| posix_single_quote(&dir.to_string_lossy());
    let msg = match daemon {
        Some(DaemonState::Leased(dir)) => format!(
            "iOS simulator {udid} is in use by a run in the Déjà daemon (pid {pid}, DEJA_DAEMON_DIR={}); wait for that run to finish, or stop the daemon with `DEJA_DAEMON_DIR={} deja daemon stop`",
            dir.display(),
            quoted(dir)
        ),
        Some(DaemonState::DidNotRelease(dir) | DaemonState::Unreachable(dir)) => format!(
            "iOS simulator {udid} is held by a Déjà daemon (pid {pid}, DEJA_DAEMON_DIR={}) that did not release it; run `DEJA_DAEMON_DIR={} deja daemon stop`",
            dir.display(),
            quoted(dir)
        ),
        None if holder.is_some() => format!(
            "iOS simulator {udid} is in use by another Déjà process (pid {pid}); wait for it to finish or use a different simulator"
        ),
        None => format!(
            "iOS simulator {udid} is locked by another Déjà session; if a Déjà daemon is running, `deja daemon stop` releases it"
        ),
    };
    DriverFactoryError::Runtime(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    const UDID: &str = "BA555783-AC7E-46E3-B749-34F9499B2C2B";

    fn temp_locks_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("deja-simlock-{tag}-{}-{nanos}", std::process::id()))
    }

    /// Holds the lock in this process but records a foreign holder, as another process would.
    fn hold_as(dir: &Path, pid: u32, owner: Option<&str>) -> deja_driver_ios::SimulatorLockGuard {
        let guard = acquire_simulator_lock_in_dir(dir, UDID).unwrap();
        let record = SimulatorLockHolder {
            pid,
            owner: owner.map(str::to_string),
        };
        std::fs::write(guard.lock_path(), serde_json::to_vec(&record).unwrap()).unwrap();
        guard
    }

    fn message(err: DriverFactoryError) -> String {
        match err {
            DriverFactoryError::Runtime(msg) => msg,
            other => panic!("expected Runtime, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn free_simulator_passes_without_asking_any_daemon() {
        let dir = temp_locks_dir("free");
        preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
            panic!("must not contact a daemon when the lock is free")
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn idle_daemon_holder_is_asked_to_release_and_the_run_proceeds() {
        let dir = temp_locks_dir("idle");
        let guard = Mutex::new(Some(hold_as(&dir, 1, Some("deja-daemon:/tmp/dj-daemon"))));
        let asked = Mutex::new(None);
        preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |daemon_dir, _| {
            *asked.lock().unwrap() = Some(daemon_dir);
            // The daemon shuts its idle driver down, which frees the simulator lock.
            guard.lock().unwrap().take();
            async { Ok(ReleaseIdleOutcome::Released) }
        })
        .await
        .unwrap();
        assert_eq!(
            asked.lock().unwrap().as_deref(),
            Some(Path::new("/tmp/dj-daemon"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn leased_daemon_holder_yields_wait_or_stop_guidance() {
        let dir = temp_locks_dir("leased");
        let _guard = hold_as(&dir, 4242, Some("deja-daemon:/tmp/dj-daemon"));
        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                Ok(ReleaseIdleOutcome::Busy)
            })
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(
            msg.contains("in use by a run in the Déjà daemon (pid 4242"),
            "{msg}"
        );
        assert!(
            msg.contains("DEJA_DAEMON_DIR=/tmp/dj-daemon deja daemon stop"),
            "{msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unreachable_daemon_holder_yields_stop_guidance() {
        let dir = temp_locks_dir("unreach");
        let _guard = hold_as(&dir, 4242, Some("deja-daemon:/tmp/dj-daemon"));
        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                Err(ReleaseError::Failed("connection refused".to_string()))
            })
            .await
            .unwrap_err();
        assert!(message(err).contains("that did not release it"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_daemon_and_unknown_holders_are_named_without_contacting_a_daemon() {
        let dir = temp_locks_dir("cli");
        let guard = hold_as(&dir, 777, None);
        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                panic!("a non-daemon holder must not be asked to release")
            })
            .await
            .unwrap_err();
        assert!(message(err).contains("another Déjà process (pid 777)"));

        std::fs::write(guard.lock_path(), b"not a record").unwrap();
        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                panic!("an unknown holder must not be asked to release")
            })
            .await
            .unwrap_err();
        assert!(message(err).contains("`deja daemon stop` releases it"));
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancellation_during_release_is_reported_as_cancelled() {
        let dir = temp_locks_dir("cancel");
        let _guard = hold_as(&dir, 4242, Some("deja-daemon:/tmp/dj daemon"));
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let err = preflight_simulator_lock_with(&dir, UDID, &cancel, |_, _| async move {
            c2.cancel();
            std::future::pending::<ReleaseResult>().await
        })
        .await
        .unwrap_err();
        assert!(matches!(err, DriverFactoryError::Cancelled), "{err:?}");

        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                Err(ReleaseError::Cancelled)
            })
            .await
            .unwrap_err();
        assert!(matches!(err, DriverFactoryError::Cancelled), "{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_guidance_shell_quotes_the_daemon_dir() {
        let dir = temp_locks_dir("quote");
        let _guard = hold_as(&dir, 4242, Some("deja-daemon:/tmp/dj daemon"));
        let err =
            preflight_simulator_lock_with(&dir, UDID, &CancellationToken::new(), |_, _| async {
                Ok(ReleaseIdleOutcome::Busy)
            })
            .await
            .unwrap_err();
        assert!(message(err).contains("DEJA_DAEMON_DIR='/tmp/dj daemon' deja daemon stop"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn replacement_daemon_is_treated_as_an_unknown_holder() {
        let dir = temp_locks_dir("replaced");
        let _guard = hold_as(&dir, 4242, Some("deja-daemon:/tmp/dj-daemon"));
        let seen_pid = Mutex::new(0);
        let err = preflight_simulator_lock_with(
            &dir,
            UDID,
            &CancellationToken::new(),
            |_, holder_pid| {
                *seen_pid.lock().unwrap() = holder_pid;
                async { Err(ReleaseError::NotHolder) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(*seen_pid.lock().unwrap(), 4242);
        let msg = message(err);
        assert!(!msg.contains("DEJA_DAEMON_DIR="), "{msg}");
        assert!(
            !msg.contains("daemon stop"),
            "no stop advice for a daemon known not to hold the simulator: {msg}"
        );
        assert!(msg.contains("pid 4242"), "{msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
