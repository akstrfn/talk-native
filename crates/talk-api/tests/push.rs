use futures_util::{SinkExt, StreamExt};
use talk_api::{AccountSession, Capabilities, Client, Credentials, PushEvent::*, PushOrigin};
use tokio::{
    net::TcpListener,
    time::{Duration, timeout},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

fn configured(listener: &TcpListener, endpoint: &str) -> Client {
    let base = format!("http://{}/cloud", listener.local_addr().unwrap());
    let mut caps = Capabilities::default();
    caps.push_websocket_endpoint = Some(endpoint.into());
    let client = Client::for_server(&base).unwrap();
    client
        .set_session(
            AccountSession::new(
                base,
                Credentials::new("alice", " opaque "),
                "Alice",
                "alice",
            )
            .with_capabilities(caps),
        )
        .unwrap();
    client
}

#[tokio::test]
async fn authenticated_only_bounded_socket_and_targeted_events() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = configured(&listener, "/push?q=a%2Bb");
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let n = stream.peek(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"GET /cloud/push?q=a%2Bb HTTP/1.1"));
            let mut ws = accept_async(&mut stream).await.unwrap();
            for expected in ["alice", " opaque "] {
                assert!(ws.next().await.unwrap().unwrap() == Message::text(expected));
            }
            ws.send(Message::text(" Authenticated ")).await.unwrap();
            ws.send(Message::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(ws.next().await, Some(Ok(Message::Pong(_)))));
            for text in [
                r#"{"type":"chat","roomToken":"A"}"#,
                r#"{"type":"room","roomToken":"A","conversationToken":"B"}"#,
                "notify_file",
                "?",
            ] {
                ws.send(Message::text(text)).await.unwrap();
            }
            ws.send(Message::text("z".repeat(65537))).await.unwrap();
        };
        let mut events = vec![];
        tokio::join!(
            server,
            client.connect_push(PushOrigin::Account, |e| {
                assert_eq!(
                    client.push_connected(),
                    !matches!(e, Disconnected | Unavailable)
                );
                events.push(e)
            })
        );
        assert!(!client.push_connected());
        assert_eq!(
            events,
            [
                Connected,
                MessageChanged { token: "A".into() },
                RefreshRequested,
                RefreshRequested,
                RefreshRequested,
                Disconnected
            ]
        );
    })
    .await
    .expect("push deadline");
}

#[tokio::test]
async fn unsafe_endpoints_preauth_and_cancelled_handshakes() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for path in [
            "//other",
            "/a/../push",
            "/a/%2e./push",
            "/bad%",
            "/x\\y",
            "/x#y",
            "https://127.0.0.1",
            "ws://127.0.0.1:0/",
            &format!("ws://{addr}/other/push"),
            &format!("ws://{addr}/cloud-other/push"),
            &format!("ws://{addr}/cloud/../push"),
            &format!("ws://user@{addr}/"),
            &format!("wss://{addr}/"),
        ] {
            let client = configured(&listener, path);
            let mut events = vec![];
            client
                .connect_push(PushOrigin::Account, |e| events.push(e))
                .await;
            assert_eq!(events, [Unavailable]);
        }
        let client = configured(&listener, &format!("ws://{addr}/cloud/push"));
        let reject = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            for _ in 0..2 {
                assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))))
            }
            ws.send(Message::text("notify_activity")).await.unwrap();
        };
        let mut events = vec![];
        tokio::join!(
            reject,
            client.connect_push(PushOrigin::Account, |e| events.push(e))
        );
        assert_eq!(events, [Unavailable]);
        for clear in [false, true] {
            let cancel = async {
                let (mut conn, _) = listener.accept().await.unwrap();
                use tokio::io::AsyncReadExt;
                let mut head = vec![0; 4096];
                assert!(conn.read(&mut head).await.unwrap() > 0);
                if clear {
                    client.clear_session()
                } else {
                    client.disconnect_push().await;
                }
                while conn.read(&mut head).await.unwrap_or_default() > 0 {}
            };
            tokio::join!(
                cancel,
                client.connect_push(PushOrigin::Account, |_| panic!("stale event"))
            );
        }
    })
    .await
    .expect("cancellation deadline");
}
