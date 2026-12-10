#![allow(clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::time::Duration;

use aether_protocol::{ClientFrame, ErrorCode, ErrorReply, PROTOCOL_VERSION, ServerFrame};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufStream};
use tokio::net::UnixListener;

use super::*;

#[tokio::test]
async fn local_lifecycle_can_shut_down_a_protocol_13_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("old.sock");
    let listener = UnixListener::bind(&socket).expect("bind");
    let daemon = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("first connection");
        let mut stream = BufStream::new(stream);
        let hello = receive(&mut stream).await;
        assert!(
            matches!(hello.command, Command::Hello(hello) if hello.protocol_version == PROTOCOL_VERSION)
        );
        let refusal = Err(ErrorReply::new(
            ErrorCode::Incompatible,
            "client protocol is not served: this daemon speaks 12 to 13",
        ));
        send(&mut stream, hello.id, refusal).await;
        drop(stream);

        let (stream, _) = listener.accept().await.expect("legacy connection");
        let mut stream = BufStream::new(stream);
        let hello = receive(&mut stream).await;
        assert!(matches!(hello.command, Command::Hello(hello) if hello.protocol_version == 13));
        let welcome: Welcome = serde_json::from_value(serde_json::json!({
            "protocol_version": 13,
            "daemon_version": "0.1.1",
            "instance_id": "legacy-daemon",
            "schema_version": 18,
            "pid": std::process::id(),
        }))
        .expect("legacy welcome");
        send(&mut stream, hello.id, Ok(Reply::Welcome(welcome))).await;
        let request = receive(&mut stream).await;
        assert!(matches!(request.command, Command::Shutdown));
        send(&mut stream, request.id, Ok(Reply::Ok)).await;
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        let peers_checked = Cell::new(0);
        let local = LocalPeer::connect(&socket, |_| {
            peers_checked.set(peers_checked.get() + 1);
            Ok(())
        })
        .await
        .expect("legacy daemon");
        assert_eq!(peers_checked.get(), 2);
        assert_eq!(local.welcome().expect("welcome").daemon_version, "0.1.1");
        local.shutdown().await.expect("legacy shutdown");
        daemon.await.expect("daemon task");
    })
    .await
    .expect("test is bounded");
}

async fn receive(stream: &mut BufStream<UnixStream>) -> ClientFrame {
    let mut line = String::new();
    let bytes = stream.read_line(&mut line).await.expect("client frame");
    assert!(bytes > 0);
    assert_eq!(line.len(), bytes);
    aether_protocol::decode(&line).expect("decode")
}

async fn send(
    stream: &mut BufStream<UnixStream>,
    id: u64,
    result: std::result::Result<Reply, ErrorReply>,
) {
    assert!(id > 0);
    let reply = aether_protocol::encode(&ServerFrame::Reply { id, result }).expect("encode");
    assert!(reply.ends_with('\n'));
    stream.write_all(reply.as_bytes()).await.expect("reply");
    stream.flush().await.expect("flush");
}
