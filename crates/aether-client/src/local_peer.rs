use std::io;
use std::path::Path;
use tokio::net::UnixStream;

use aether_protocol::{Command, Hello, Reply, Welcome, compat};

use crate::{
    Client, ClientError, DEFAULT_REQUEST_TIMEOUT, Result, Transport, expect_ok, negotiation,
    unexpected,
};

/// Hello and Shutdown also work on the published v0.1 daemons (protocol 13).
const EARLIEST_LIFECYCLE_PROTOCOL: u32 = 13;

/// A local connection limited to inspecting and shutting down a daemon.
#[derive(Debug)]
pub struct LocalPeer {
    client: Client,
}

impl LocalPeer {
    /// The kernel's PID for a Unix peer owned by this effective user.
    pub fn same_user_pid(stream: &UnixStream) -> io::Result<u32> {
        let creds = stream.peer_cred()?;
        if creds.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "socket belongs to another user",
            ));
        }
        creds
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid > 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::Unsupported, "socket peer has no process ID")
            })
    }

    /// Check the OS peer on every connection, including a negotiation retry.
    pub async fn connect(
        path: &Path,
        check_peer: impl Fn(&UnixStream) -> std::io::Result<()>,
    ) -> Result<LocalPeer> {
        debug_assert!(!path.as_os_str().is_empty());
        let open = || async {
            let stream = UnixStream::connect(path).await?;
            check_peer(&stream)?;
            Ok::<_, std::io::Error>(Transport::Unix(stream))
        };
        let result = negotiation::newest_common(|version| {
            let open = &open;
            async move {
                Client::open_at(open().await?, None, version, Some(DEFAULT_REQUEST_TIMEOUT)).await
            }
        })
        .await;
        let client = match result {
            Ok(client) => client,
            Err(error @ ClientError::Incompatible(_)) => {
                let Some(version) = legacy_version(&error.to_string()) else {
                    return crate::manager::name_socket(path, Err(error));
                };
                greet_legacy(open().await?, version).await?
            }
            Err(error) => return Err(error),
        };
        Ok(LocalPeer { client })
    }

    pub fn welcome(&self) -> Option<&Welcome> {
        self.client.welcome()
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.shutdown_with_enqueue_notice(|| {}).await
    }

    /// Notify the caller once Shutdown is queued for the writer. From that
    /// point a connection failure or cancellation leaves delivery uncertain.
    pub async fn shutdown_with_enqueue_notice(&self, queued: impl FnOnce()) -> Result<()> {
        debug_assert!(self.welcome().is_some());
        let response = self
            .client
            .request_with_enqueue_notice(Command::Shutdown, queued)
            .await?;
        expect_ok(response.reply)
    }
}

fn legacy_version(refusal: &str) -> Option<u32> {
    let window = compat::served_window(refusal)?;
    let version = *window.end();
    (EARLIEST_LIFECYCLE_PROTOCOL..compat::MIN_PROTOCOL_VERSION)
        .contains(&version)
        .then_some(version)
}

async fn greet_legacy(transport: Transport, version: u32) -> Result<Client> {
    debug_assert!((EARLIEST_LIFECYCLE_PROTOCOL..compat::MIN_PROTOCOL_VERSION).contains(&version));
    let mut client = Client::from_transport(transport);
    let mut hello = Hello::new("aether", env!("CARGO_PKG_VERSION"));
    hello.protocol_version = version;
    match client.request(Command::Hello(hello)).await? {
        Reply::Welcome(welcome) if welcome.protocol_version == version => {
            client.welcome = Some(welcome);
            Ok(client)
        }
        Reply::Welcome(welcome) => Err(ClientError::Malformed(format!(
            "asked for protocol {version} and the daemon answered with {}",
            welcome.protocol_version
        ))),
        other => Err(unexpected("welcome", &other)),
    }
}

#[cfg(test)]
#[path = "local_peer_tests.rs"]
mod tests;
