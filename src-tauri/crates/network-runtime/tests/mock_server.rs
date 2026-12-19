use deltamod_network_runtime::import_download::{DownloadPolicy, HostAllowlist};
use deltamod_network_runtime::{Client, Provider, RuntimeError};
use serde_json::json;
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{watch, Notify},
};

async fn read_request_path(socket: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 512];
    while request.len() < 8192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = socket.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..count]);
    }
    let text = std::str::from_utf8(&request).ok()?;
    let line = text.lines().next()?;
    line.split_whitespace().nth(1).map(str::to_owned)
}

#[tokio::test]
async fn mock_server_is_not_contacted_for_insecure_endpoint() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_ok()
    });

    let client = Client::new(Duration::from_secs(2), 1, Duration::ZERO).unwrap();
    let result = client
        .json::<serde_json::Value>(
            Provider::Nexus,
            &format!("http://{address}/redirect"),
            Some("credential-must-not-be-sent"),
        )
        .await;
    assert!(matches!(result, Err(RuntimeError::Url(_))));
    assert!(!accepted.await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_mod_shop_query_completes_while_transfers_budget_is_saturated() {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        panic!("expected IPv4 loopback address");
    };
    let active_transfers = Arc::new(AtomicUsize::new(0));
    let transfers_ready = Arc::new(Notify::new());
    let release_transfers = Arc::new(Notify::new());
    let server_active = Arc::clone(&active_transfers);
    let server_ready = Arc::clone(&transfers_ready);
    let server_release = Arc::clone(&release_transfers);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let active = Arc::clone(&server_active);
            let ready = Arc::clone(&server_ready);
            let release = Arc::clone(&server_release);
            tokio::spawn(async move {
                let Some(path) = read_request_path(&mut socket).await else {
                    return;
                };
                if path.starts_with("/mmdl/") {
                    let headers = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
                    if socket.write_all(headers).await.is_err() {
                        return;
                    }
                    if socket.write_all(&vec![7_u8; 2048]).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    if active.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                        ready.notify_waiters();
                    }
                    release.notified().await;
                } else if path == "/apiv11/Mod/662826/ProfilePage" {
                    let body = serde_json::to_vec(&json!({
                        "_idRow": 662826,
                        "_sName": "Concurrent Browse Mod",
                        "_aFiles": [{"_idRow": 456, "_sDownloadUrl": "https://gamebanana.com/dl/456"}]
                    }))
                    .unwrap();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                }
            });
        }
    });

    let client = Client::new(Duration::from_secs(5), 2, Duration::ZERO)
        .unwrap()
        .with_loopback_host("gamebanana.com", address)
        .with_loopback_host("files.gamebanana.com", address);

    let (cancel_a_tx, cancel_a_rx) = watch::channel(false);
    let (cancel_b_tx, cancel_b_rx) = watch::channel(false);
    let (cancel_queued_tx, cancel_queued_rx) = watch::channel(false);

    let client_a = client.clone();
    let download_a = tokio::spawn(async move {
        client_a
            .download_allowlisted(
                "stalled-a".into(),
                "https://files.gamebanana.com/mmdl/1",
                HostAllowlist::GAMEBANANA,
                DownloadPolicy::mods(),
                &cancel_a_rx,
                |_| {},
            )
            .await
    });
    let client_b = client.clone();
    let download_b = tokio::spawn(async move {
        client_b
            .download_allowlisted(
                "stalled-b".into(),
                "https://files.gamebanana.com/mmdl/2",
                HostAllowlist::GAMEBANANA,
                DownloadPolicy::mods(),
                &cancel_b_rx,
                |_| {},
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(3), transfers_ready.notified())
        .await
        .expect("both allowed transfers should reach mid-stream");
    assert_eq!(client.available_transfer_permits(), 0);

    // A 3rd transfer queues behind the 2-permit transfer semaphore without starving API calls.
    let client_queued = client.clone();
    let download_queued = tokio::spawn(async move {
        client_queued
            .download_allowlisted(
                "queued-c".into(),
                "https://files.gamebanana.com/mmdl/3",
                HostAllowlist::GAMEBANANA,
                DownloadPolicy::mods(),
                &cancel_queued_rx,
                |_| panic!("queued download must not progress while transfer budget is full"),
            )
            .await
    });
    tokio::task::yield_now().await;
    assert_eq!(active_transfers.load(Ordering::Acquire), 2);

    let started = Instant::now();
    let profile: serde_json::Value = tokio::time::timeout(
        Duration::from_secs(1),
        client.json(
            Provider::GameBanana,
            "https://gamebanana.com/apiv11/Mod/662826/ProfilePage",
            None,
        ),
    )
    .await
    .expect("browse request must not block behind active downloads")
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(profile["_sName"], "Concurrent Browse Mod");

    cancel_queued_tx.send(true).unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), download_queued)
            .await
            .unwrap()
            .unwrap(),
        Err(RuntimeError::Cancelled)
    ));

    cancel_a_tx.send(true).unwrap();
    cancel_b_tx.send(true).unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), download_a)
            .await
            .unwrap()
            .unwrap(),
        Err(RuntimeError::Cancelled)
    ));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), download_b)
            .await
            .unwrap()
            .unwrap(),
        Err(RuntimeError::Cancelled)
    ));
    assert_eq!(client.available_transfer_permits(), 2);

    release_transfers.notify_waiters();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_stream_cancellation_aborts_allowlisted_download_and_restores_transfer_slot() {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        panic!("expected IPv4 loopback address");
    };
    let release = Arc::new(Notify::new());
    let server_release = Arc::clone(&release);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let release = Arc::clone(&server_release);
            tokio::spawn(async move {
                let Some(path) = read_request_path(&mut socket).await else {
                    return;
                };
                if path == "/mmdl/stalled" {
                    let headers = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(headers).await;
                    let _ = socket.write_all(&vec![0xAB_u8; 4096]).await;
                    let _ = socket.flush().await;
                    release.notified().await;
                } else if path == "/mmdl/complete" {
                    let payload = b"healthy-archive-bytes";
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(headers.as_bytes()).await;
                    let _ = socket.write_all(payload).await;
                }
            });
        }
    });

    let client = Client::new(Duration::from_secs(5), 1, Duration::ZERO)
        .unwrap()
        .with_loopback_host("files.gamebanana.com", address);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let chunk_observed = Arc::new(Notify::new());
    let chunk_signal = Arc::clone(&chunk_observed);
    let worker_client = client.clone();

    let in_flight = tokio::spawn(async move {
        worker_client
            .download_allowlisted(
                "cancel-op-1".into(),
                "https://files.gamebanana.com/mmdl/stalled",
                HostAllowlist::GAMEBANANA,
                DownloadPolicy::mods(),
                &cancel_rx,
                move |progress| {
                    if progress.completed >= 4096 {
                        chunk_signal.notify_one();
                    }
                },
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(3), chunk_observed.notified())
        .await
        .expect("download should write initial chunk before cancellation");
    assert_eq!(client.available_transfer_permits(), 0);

    let cancelled_at = Instant::now();
    cancel_tx.send(true).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(1), in_flight)
        .await
        .expect("cancelled download must abort promptly without waiting for stall timeout")
        .unwrap();
    assert!(matches!(outcome, Err(RuntimeError::Cancelled)));
    assert!(cancelled_at.elapsed() < Duration::from_secs(1));
    assert_eq!(client.available_transfer_permits(), 1);

    // Proves the 1-permit transfer slot and temporary state were cleanly released.
    let (_fresh_tx, fresh_rx) = watch::channel(false);
    let completed = tokio::time::timeout(
        Duration::from_secs(2),
        client.download_allowlisted(
            "followup-op-2".into(),
            "https://files.gamebanana.com/mmdl/complete",
            HostAllowlist::GAMEBANANA,
            DownloadPolicy::mods(),
            &fresh_rx,
            |_| {},
        ),
    )
    .await
    .expect("subsequent download must not starve after cancellation")
    .unwrap();
    assert_eq!(completed.bytes, b"healthy-archive-bytes".len() as u64);
    let temp_path = completed.path.clone();
    assert!(temp_path.is_file());
    drop(completed);
    assert!(!temp_path.exists());

    release.notify_waiters();
    server.abort();
}
