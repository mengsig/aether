//! Fail-closed signalling for a daemon that refuses the shutdown protocol.

#[cfg(target_os = "linux")]
use anyhow::Context as _;

pub struct Peer {
    #[cfg(target_os = "linux")]
    pid: i32,
    #[cfg(target_os = "linux")]
    pidfd: std::os::fd::OwnedFd,
}

impl Peer {
    #[cfg(target_os = "linux")]
    pub fn identify(stream: &tokio::net::UnixStream) -> anyhow::Result<Self> {
        let cred = stream
            .peer_cred()
            .context("reading socket peer credentials")?;
        let pid = cred.pid().context("socket peer has no process ID")?;
        validate_identity(pid, cred.uid(), nix::unistd::geteuid().as_raw())?;
        // SO_PEERPIDFD pins the socket's process, unlike pidfd_open(peer_pid),
        // which could pin an unrelated process after PID reuse.
        let pidfd = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerPidfd)
            .context("obtaining socket peer pidfd (requires Linux 6.5 or newer)")?;
        Ok(Self { pid, pidfd })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn identify(_stream: &tokio::net::UnixStream) -> anyhow::Result<Self> {
        anyhow::bail!("this platform cannot pin the socket peer for race-free signalling")
    }

    pub fn pid(&self) -> i32 {
        #[cfg(target_os = "linux")]
        return self.pid;
        #[cfg(not(target_os = "linux"))]
        unreachable!("identification is unsupported on this platform")
    }

    /// SIGTERM the pinned daemon; whether it exited within `patience`, which
    /// may be zero to signal only. It is never killed: a daemon that has not
    /// exited may still be stopping.
    #[cfg(target_os = "linux")]
    pub async fn terminate(self, patience: std::time::Duration) -> anyhow::Result<bool> {
        assert!(
            self.pid > 1,
            "an identified peer is neither init nor invalid"
        );
        // `register` is unsafe (forbidden here); an owned pidfd moved in stays the
        // same open fd for the AsyncFd's life, which is the contract it asks for.
        #[allow(deprecated)]
        let pidfd = tokio::io::unix::AsyncFd::new(self.pidfd)
            .context("watching the pinned daemon for exit before signalling")?;
        rustix::process::pidfd_send_signal(pidfd.get_ref(), rustix::process::Signal::TERM)
            .with_context(|| format!("sending SIGTERM to the pinned daemon (pid {})", self.pid))?;
        if patience.is_zero() {
            return Ok(false);
        }
        match tokio::time::timeout(patience, pidfd.readable()).await {
            Ok(ready) => {
                let _ready = ready.context("waiting for the signalled daemon to exit")?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn terminate(self, _patience: std::time::Duration) -> anyhow::Result<bool> {
        anyhow::bail!("race-free signalling is unsupported on this platform")
    }
}

/// The daemon process a stop waits for, pinned by its pid while it still
/// answered, so a replacement that takes its lock is never mistaken for it.
/// Linux pins it with a pidfd; elsewhere its pid is probed, which a reuse of
/// that pid within the stop could fool.
pub struct Exit {
    #[cfg(target_os = "linux")]
    pidfd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    #[cfg(not(target_os = "linux"))]
    pid: rustix::process::Pid,
}

/// How often a probed pid is checked where no pidfd exists.
#[cfg(not(target_os = "linux"))]
const EXIT_PROBE: std::time::Duration = std::time::Duration::from_millis(25);

fn daemon_pid(pid: u32) -> anyhow::Result<rustix::process::Pid> {
    use anyhow::Context as _;
    let raw = i32::try_from(pid).context("daemon pid out of range")?;
    anyhow::ensure!(raw > 1, "refusing to watch invalid or init pid {pid}");
    rustix::process::Pid::from_raw(raw).context("daemon pid is not positive")
}

impl Exit {
    /// Pin `pid`; `None` when no such process is running.
    #[cfg(target_os = "linux")]
    pub fn pin(pid: u32) -> anyhow::Result<Option<Self>> {
        let pid = daemon_pid(pid)?;
        match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
            Ok(fd) => {
                // As in `terminate`: an owned fd moved in stays open for the AsyncFd's life.
                #[allow(deprecated)]
                let pidfd =
                    tokio::io::unix::AsyncFd::new(fd).context("watching the daemon for exit")?;
                Ok(Some(Self { pidfd }))
            }
            Err(rustix::io::Errno::SRCH) => Ok(None),
            Err(error) => Err(anyhow::Error::new(error).context("pinning the daemon process")),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn pin(pid: u32) -> anyhow::Result<Option<Self>> {
        let pid = daemon_pid(pid)?;
        match rustix::process::test_kill_process(pid) {
            Ok(()) => Ok(Some(Self { pid })),
            Err(rustix::io::Errno::SRCH) => Ok(None),
            Err(error) => Err(anyhow::Error::new(error).context("probing the daemon process")),
        }
    }

    /// Resolves once the pinned process has exited.
    #[cfg(target_os = "linux")]
    pub async fn exited(&self) -> anyhow::Result<()> {
        let _ready = self
            .pidfd
            .readable()
            .await
            .context("waiting for the daemon to exit")?;
        Ok(())
    }

    /// Resolves once the probed pid is gone.
    #[cfg(not(target_os = "linux"))]
    pub async fn exited(&self) -> anyhow::Result<()> {
        loop {
            match rustix::process::test_kill_process(self.pid) {
                Err(rustix::io::Errno::SRCH) => return Ok(()),
                Ok(()) => tokio::time::sleep(EXIT_PROBE).await,
                Err(error) => {
                    return Err(anyhow::Error::new(error).context("probing the daemon process"));
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn validate_identity(pid: i32, uid: u32, our_uid: u32) -> anyhow::Result<()> {
    anyhow::ensure!(pid > 1, "refusing to signal invalid or init peer pid {pid}");
    anyhow::ensure!(
        pid != std::process::id() as i32,
        "this process is itself listening on the socket"
    );
    anyhow::ensure!(
        uid == our_uid,
        "socket peer belongs to uid {uid}, not our uid {our_uid}"
    );
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[allow(clippy::expect_used)]
    fn owned_child() -> (std::process::Child, Peer) {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("child");
        let pid = child.id() as i32;
        // This child is ours and unreaped, so its numeric PID cannot be reused.
        let pidfd = rustix::process::pidfd_open(
            rustix::process::Pid::from_raw(pid).expect("positive pid"),
            rustix::process::PidfdFlags::empty(),
        )
        .expect("pin owned child");
        (child, Peer { pid, pidfd })
    }

    #[tokio::test]
    async fn a_pinned_process_receives_sigterm() {
        let (mut child, peer) = owned_child();
        let result = peer.terminate(std::time::Duration::from_secs(5)).await;
        if !matches!(result, Ok(true)) && child.try_wait().expect("status").is_none() {
            child.kill().expect("clean up child");
        }
        let status = child.wait().expect("reap child");
        assert!(result.expect("SIGTERM"), "the child exits on SIGTERM");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(15)
        );
    }

    #[tokio::test]
    async fn an_exited_peer_is_an_error_not_a_numeric_pid_fallback() {
        let (mut child, peer) = owned_child();
        child.kill().expect("stop owned child");
        child.wait().expect("reap owned child");
        let error = peer
            .terminate(std::time::Duration::from_secs(5))
            .await
            .expect_err("cannot signal an exited peer");
        assert_eq!(
            error.downcast_ref::<rustix::io::Errno>(),
            Some(&rustix::io::Errno::SRCH)
        );
    }

    #[tokio::test]
    async fn a_pinned_exit_resolves_only_once_the_process_ends() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("child");
        let exit = Exit::pin(child.id()).expect("pin").expect("the child runs");
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(100), exit.exited()).await;
        child.kill().expect("stop owned child");
        assert!(early.is_err(), "a running process has not exited");
        tokio::time::timeout(std::time::Duration::from_secs(5), exit.exited())
            .await
            .expect("the exit is seen")
            .expect("readable");
        child.wait().expect("reap owned child");
        assert!(Exit::pin(1).is_err(), "init is never watched");
    }

    #[test]
    fn invalid_self_and_foreign_peers_are_rejected() {
        for pid in [-1, 0, 1, std::process::id() as i32] {
            assert!(validate_identity(pid, 1000, 1000).is_err());
        }
        assert!(validate_identity(2, 1001, 1000).is_err());
        assert!(validate_identity(2, 1000, 1000).is_ok());
    }
}
