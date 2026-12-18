//! One REAL integration test (DESIGN.md §5/§11): two actual iroh endpoints in one
//! process, talking over a real QUIC connection on loopback, converging via the
//! same `sync_full` driver as everything else. This proves the transport is
//! wired correctly end to end — not mocked.

use std::time::Duration;

use riftpipe::sync::sync_full;
use riftpipe::file_types::text::EgWalkerText;
use riftpipe::net::transport::{accept_link, bind_accept, bind_connect, connect_link, local_addr};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_real_iroh_clients_converge() {
    let server = bind_accept().await.expect("bind accept endpoint");
    let client = bind_connect().await.expect("bind connect endpoint");
    let server_addr = local_addr(&server).await;

    let mut doc_s = EgWalkerText::new("server");
    doc_s.edit_to("from-server\n");
    let mut doc_c = EgWalkerText::new("client");
    doc_c.edit_to("from-client\n");

    let server_side = async {
        let mut link = accept_link(&server).await.expect("accept link");
        sync_full(&mut doc_s, &mut link, 1).await.expect("server sync");
    };
    let client_side = async {
        let mut link = connect_link(&client, server_addr.clone())
            .await
            .expect("connect link");
        sync_full(&mut doc_c, &mut link, 1).await.expect("client sync");
    };

    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(server_side, client_side);
    })
    .await
    .expect("real iroh exchange timed out");

    assert_eq!(doc_s.content(), doc_c.content(), "real replicas diverged");
    assert!(doc_s.content().contains("from-server"));
    assert!(doc_s.content().contains("from-client"));

    server.close().await;
    client.close().await;
}

/// `IrohSource::recv` must be cancel-safe: the folder session's `select!`
/// drops an in-flight `recv` on every timer tick. Here the receiver wraps each
/// `recv` in a short timeout while the sender writes the raw wire bytes of
/// large frames and HOLDS at points inside each frame (inside the length
/// prefix, just after it, mid-body) until the receiver has cancelled two recvs
/// since the held bytes were flushed. The second of those recvs started after
/// the flush, so it read the partial frame and was then dropped waiting for
/// the rest — a mid-frame cancel at every hold, however fast the link is.
/// Every frame must still arrive whole and in order. (With `read_exact`, a
/// cancelled read lost its partial bytes and the length-prefixed framing
/// desynced.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_recv_never_loses_or_corrupts_frames() {
    use std::sync::Arc;
    use riftpipe::net::transport::ALPN;
    use riftpipe::net::{Counters, Source};

    const FRAMES: usize = 40;
    const RECV_TIMEOUT: Duration = Duration::from_millis(5);
    fn frame(i: usize) -> Vec<u8> {
        (0..(100_000 + i * 997)).map(|j| (i * 31 + j) as u8).collect()
    }
    /// Offsets into a frame's wire bytes (`u32 LE length + body`) where the
    /// sender holds: inside the length prefix, one byte into the body, mid-body.
    fn holds(body_len: usize) -> [usize; 3] {
        [2, 5, 4 + body_len / 2]
    }

    let server = bind_accept().await.expect("bind accept endpoint");
    let client = bind_connect().await.expect("bind connect endpoint");
    let server_addr = local_addr(&server).await;
    // How many recvs the receiver has cancelled, published for the sender.
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::watch::channel(0usize);

    tokio::time::timeout(Duration::from_secs(30), async {
        let receiver = async {
            let link = accept_link(&server).await.expect("accept link");
            let (_sink, mut src) = link.into_halves(Arc::new(Counters::default()));
            let mut got = Vec::new();
            while got.len() < FRAMES {
                match tokio::time::timeout(RECV_TIMEOUT, src.recv()).await {
                    Err(_) => cancelled_tx.send_modify(|c| *c += 1),
                    Ok(r) => got.push(r.expect("recv ok").expect("frame, not EOF")),
                }
            }
            got
        };
        let sender = async {
            // The raw stream (not `IrohSink`, which writes whole frames) so a
            // frame can be cut anywhere.
            let conn = client.connect(server_addr.clone(), ALPN).await.expect("connect");
            let (mut send, _recv) = conn.open_bi().await.expect("open bi-stream");
            let mut held = 0usize;
            for i in 0..FRAMES {
                let body = frame(i);
                let mut wire = (body.len() as u32).to_le_bytes().to_vec();
                wire.extend_from_slice(&body);
                let mut from = 0;
                for to in holds(body.len()) {
                    send.write_all(&wire[from..to]).await.expect("write piece");
                    let seen = *cancelled_rx.borrow_and_update();
                    cancelled_rx
                        .wait_for(|c| *c >= seen + 2)
                        .await
                        .expect("receiver alive");
                    held += 1;
                    from = to;
                }
                send.write_all(&wire[from..]).await.expect("write rest");
            }
            (conn, send, held)
        };
        let (got, (_conn, _send, held)) = tokio::join!(receiver, sender);
        let cancelled = *cancelled_rx.borrow();
        assert_eq!(held, FRAMES * 3, "the sender held inside every frame");
        assert!(cancelled >= 2 * held, "only {cancelled} recvs cancelled for {held} holds");
        assert_eq!(got.len(), FRAMES, "every frame arrived");
        for (i, f) in got.iter().enumerate() {
            assert!(*f == frame(i), "frame {i} corrupted (len {} vs {})", f.len(), frame(i).len());
        }
    })
    .await
    .expect("cancel-safety exchange timed out");

    server.close().await;
    client.close().await;
}
