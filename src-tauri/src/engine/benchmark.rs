//! Local, deterministic Range benchmark. Run with cargo test --lib range_benchmark -- --ignored --nocapture.
use super::transfer::{run_transfer, TransferJob};
use super::{EngineEvent, HttpCtx, RateLimiter};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

#[derive(Default)]
struct Counts {
    redirects: AtomicUsize,
    ranges: AtomicUsize,
    private_headers: AtomicUsize,
}

async fn serve(data: Arc<Vec<u8>>, counts: Arc<Counts>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = server.accept().await {
            let data = data.clone();
            let counts = counts.clone();
            tokio::spawn(async move {
                let mut io = BufReader::new(socket);
                loop {
                    let mut line = String::new();
                    if !matches!(io.read_line(&mut line).await, Ok(n) if n > 0) {
                        break;
                    }
                    let redirect = line.starts_with("GET /start ");
                    let expired = line.starts_with("GET /expired ");
                    let stale = line.starts_with("GET /stale ");
                    let mut range = None;
                    loop {
                        line.clear();
                        if !matches!(io.read_line(&mut line).await, Ok(n) if n > 0) {
                            return;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        if line.starts_with("authorization:") {
                            counts.private_headers.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(bounds) = line.trim().strip_prefix("range: bytes=") {
                            let (a, b) = bounds.split_once('-').unwrap();
                            range =
                                Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                        }
                    }
                    if expired {
                        let first = counts.redirects.fetch_add(1, Ordering::Relaxed) == 0;
                        let path = if first { "stale" } else { "file" };
                        let head = format!(
                            "HTTP/1.1 302 Found\r\nLocation: /{path}\r\nContent-Length: 0\r\n\r\n"
                        );
                        if io.write_all(head.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if stale && range != Some((0, 0)) {
                        if io
                            .write_all(b"HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    if redirect {
                        counts.redirects.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(Duration::from_millis(15)).await;
                        if io.write_all(b"HTTP/1.1 302 Found\r\nLocation: /file\r\nContent-Length: 0\r\n\r\n").await.is_err() {
                            break;
                        }
                        continue;
                    }
                    counts.ranges.fetch_add(1, Ordering::Relaxed);
                    let (start, end) = range.unwrap();
                    let header = format!("HTTP/1.1 206 Partial Content\r\nETag: \"fixed\"\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\n\r\n", end-start+1,data.len());
                    if io.write_all(header.as_bytes()).await.is_err()
                        || io.write_all(&data[start..=end]).await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    base
}

async fn measure(data: &[u8], url: String, threads: u32) -> Duration {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_stop, cancel) = watch::channel(false);
    let headers = if url.ends_with("/private") {
        [("authorization".to_string(), "local-test".to_string())].into()
    } else {
        Default::default()
    };
    let http = HttpCtx::new(
        &[],
        url.parse().unwrap(),
        headers,
        0,
        false,
        0,
        cancel,
        RateLimiter::new(0),
        RateLimiter::new(0),
        tx,
    )
    .unwrap();
    let path = std::env::temp_dir().join(format!("flux-speed-{}.bin", uuid::Uuid::new_v4()));
    let job = TransferJob {
        path: path.clone(),
        threads,
        expected_hash: None,
        hls_variant: None,
        has_custom_name: true,
        ticket: None,
    };
    let start = Instant::now();
    run_transfer(http, job).await;
    let elapsed = start.elapsed();
    let mut done = false;
    while let Ok(e) = rx.try_recv() {
        match e {
            EngineEvent::Done { .. } => done = true,
            EngineEvent::Error(err) => panic!("{err}"),
            _ => {}
        }
    }
    assert!(done);
    let result = std::fs::read(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(result == data, "payload differs");
    elapsed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "loopback performance measurement, writes temporary files"]
async fn range_benchmark() {
    let data = Arc::new(
        (0..64 * 1024 * 1024u64)
            .map(|n| (n.wrapping_mul(0x9e3779b97f4a7c15) >> 56) as u8)
            .collect::<Vec<_>>(),
    );
    let counts = Arc::new(Counts::default());
    let base = serve(data.clone(), counts.clone()).await;
    for route in ["file", "start"] {
        for threads in [1, 8, 16, 32] {
            for run in 1..=3 {
                let elapsed = measure(&data, format!("{base}/{route}"), threads).await;
                println!("BENCH route={route} threads={threads} run={run} ms={:.1} MiBps={:.1} redirects={} ranges={}",
                    elapsed.as_secs_f64()*1000.,64./elapsed.as_secs_f64(),counts.redirects.swap(0,Ordering::Relaxed),counts.ranges.swap(0,Ordering::Relaxed));
            }
        }
    }
}

#[tokio::test]
async fn redirects_are_reused_and_expired_links_refreshed() {
    let data = Arc::new(vec![73; 3 * 1024 * 1024 + 7]);
    let counts = Arc::new(Counts::default());
    let base = serve(data.clone(), counts.clone()).await;
    measure(&data, format!("{base}/start"), 3).await;
    assert_eq!(counts.redirects.swap(0, Ordering::Relaxed), 1);
    measure(&data, format!("{base}/expired"), 1).await;
    assert_eq!(counts.redirects.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn cross_site_redirect_does_not_restore_private_headers() {
    let data = Arc::new(vec![42; 2 * 1024 * 1024]);
    let counts = Arc::new(Counts::default());
    let cdn = serve(data.clone(), counts.clone()).await;
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/private", origin.local_addr().unwrap());
    let requests = tokio::spawn(async move {
        let (socket, _) = origin.accept().await.unwrap();
        let mut io = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(io.read_line(&mut headers).await.unwrap() > 0);
        }
        assert!(headers.contains("authorization: local-test"));
        let head =
            format!("HTTP/1.1 302 Found\r\nLocation: {cdn}/file\r\nContent-Length: 0\r\n\r\n");
        io.write_all(head.as_bytes()).await.unwrap();
    });
    measure(&data, url, 2).await;
    requests.await.unwrap();
    assert_eq!(counts.private_headers.load(Ordering::Relaxed), 0);
    assert!(counts.ranges.load(Ordering::Relaxed) >= 3);
}

#[tokio::test]
async fn pause_and_resume_preserves_committed_ranges() {
    let data = Arc::new(
        (0..4 * 1024 * 1024 + 79)
            .map(|n| (n % 251) as u8)
            .collect::<Vec<_>>(),
    );
    let base = serve(data.clone(), Arc::new(Counts::default())).await;
    let path = std::env::temp_dir().join(format!("flux-pause-{}.bin", uuid::Uuid::new_v4()));
    let mut saved = 0;
    for pause in [true, false] {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (stop, cancel) = watch::channel(false);
        let http = HttpCtx::new(
            &[],
            format!("{base}/file").parse().unwrap(),
            Default::default(),
            0,
            false,
            0,
            cancel,
            RateLimiter::new(if pause { 2 * 1024 * 1024 } else { 0 }),
            RateLimiter::new(0),
            tx,
        )
        .unwrap();
        let job = TransferJob {
            path: path.clone(),
            threads: 2,
            expected_hash: None,
            hls_variant: None,
            has_custom_name: true,
            ticket: None,
        };
        let observe = async {
            let mut first = true;
            while let Some(event) = rx.recv().await {
                match event {
                    EngineEvent::Progress { done, .. } => {
                        if first && !pause {
                            assert_eq!(done, saved);
                        }
                        first = false;
                        if pause && done > 0 {
                            let _ = stop.send(true);
                        }
                    }
                    EngineEvent::Stopped if pause => return,
                    EngineEvent::Done { .. } if !pause => return,
                    EngineEvent::Error(e) => panic!("{e}"),
                    _ => {}
                }
            }
            panic!("unexpected terminal state");
        };
        tokio::join!(run_transfer(http, job), observe);
        if pause {
            assert!(!path.exists());
            let output = super::output::Output::new(path.clone());
            let meta = output.load_meta().unwrap();
            saved = meta.chunks.iter().map(|c| c.current - c.start).sum::<u64>();
            assert!(saved > 0 && saved < meta.total);
        }
    }
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(bytes == *data);
}
