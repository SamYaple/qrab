//! Every listener's bounds, on a real socket: the connections it serves at
//! once, the time a request's headers may take, and its shutdown.
use axum::{Router, body::Body, routing::get};
use qrab_redfish::local::{Limits, serve};
use std::{
    future::Future,
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const REQUEST: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n";

/// Serve `/healthz` and a slow `/ticks` within `limits` on a new loopback
/// port until `shutdown` completes.
async fn listen(
    limits: Limits,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ticks = || {
        futures_util::stream::unfold(0, |n| async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            (n < 5).then(|| {
                (
                    Ok::<_, std::convert::Infallible>(format!("tick {n}\n")),
                    n + 1,
                )
            })
        })
    };
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        // Five lines, 60 ms apart.
        .route(
            "/ticks",
            get(move || async move { Body::from_stream(ticks()) }),
        );
    (
        address,
        tokio::spawn(serve(listener, app, limits, shutdown)),
    )
}

/// The status line of the next response on `stream`.
async fn status_line(stream: &mut TcpStream) -> String {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        if stream.read(&mut byte).await.unwrap() == 0 {
            break;
        }
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap().trim_end().to_owned()
}

#[tokio::test]
async fn request_headers_that_arrive_too_slowly_close_the_connection() {
    let limits = Limits {
        connections: 4,
        header_read_timeout: Duration::from_millis(200),
    };
    let (address, _server) = listen(limits, std::future::pending()).await;
    let started = Instant::now();
    let (mut reader, mut writer) = TcpStream::connect(address).await.unwrap().into_split();
    // A byte every 20 ms: never idle, but the headers would take two seconds.
    let trickle = tokio::spawn(async move {
        writer
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nX-Slow: ")
            .await?;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            writer.write_all(b"a").await?;
        }
        writer.write_all(b"\r\n\r\n").await
    });
    let mut answer = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_secs(1), reader.read_to_end(&mut answer)).await;
    assert!(
        closed.is_ok(),
        "the connection outlived its header deadline"
    );
    let answer = String::from_utf8_lossy(&answer);
    assert!(!answer.contains("200 OK"), "{answer}");
    assert!(started.elapsed() >= Duration::from_millis(200));
    trickle.abort();

    // Prompt headers are answered, and the connection, idle afterwards,
    // closes once the same time has passed.
    let mut prompt = TcpStream::connect(address).await.unwrap();
    prompt.write_all(REQUEST).await.unwrap();
    assert_eq!(status_line(&mut prompt).await, "HTTP/1.1 200 OK");
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(1), prompt.read_to_end(&mut rest)).await;
    assert!(
        closed.is_ok(),
        "an idle connection outlived its header deadline"
    );
}

#[tokio::test]
async fn connections_beyond_the_limit_wait_until_one_closes() {
    let limits = Limits {
        connections: 1,
        header_read_timeout: Duration::from_secs(10),
    };
    let (address, _server) = listen(limits, std::future::pending()).await;
    let mut first = TcpStream::connect(address).await.unwrap();
    first.write_all(REQUEST).await.unwrap();
    assert_eq!(status_line(&mut first).await, "HTTP/1.1 200 OK");
    // The first connection, kept alive, holds the only place.
    let mut second = TcpStream::connect(address).await.unwrap();
    second.write_all(REQUEST).await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(300), status_line(&mut second)).await;
    assert!(early.is_err(), "a connection beyond the limit was served");
    drop(first);
    let answer = tokio::time::timeout(Duration::from_secs(2), status_line(&mut second)).await;
    assert_eq!(
        answer.expect("the waiting connection was not served once the first closed"),
        "HTTP/1.1 200 OK"
    );
}

#[tokio::test]
async fn shutdown_finishes_responses_closes_idle_connections_and_stops_accepting() {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let shutdown = async {
        let _ = stopped.await;
    };
    let (address, server) = listen(Limits::default(), shutdown).await;
    let mut idle = TcpStream::connect(address).await.unwrap();
    idle.write_all(REQUEST).await.unwrap();
    assert_eq!(status_line(&mut idle).await, "HTTP/1.1 200 OK");
    let mut busy = TcpStream::connect(address).await.unwrap();
    busy.write_all(b"GET /ticks HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(status_line(&mut busy).await, "HTTP/1.1 200 OK");
    stop.send(()).unwrap();
    let mut rest = String::new();
    tokio::time::timeout(Duration::from_secs(2), busy.read_to_string(&mut rest))
        .await
        .expect("the response's connection stayed open after it")
        .unwrap();
    assert!(rest.contains("tick 4"), "{rest}");
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("the listener outlived its connections")
        .unwrap();
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(1), idle.read_to_end(&mut rest)).await;
    assert!(closed.is_ok(), "the idle connection stayed open");
    assert!(TcpStream::connect(address).await.is_err());
}

#[tokio::test]
async fn a_response_may_take_longer_than_the_header_deadline() {
    let limits = Limits {
        connections: 4,
        header_read_timeout: Duration::from_millis(100),
    };
    let (address, _server) = listen(limits, std::future::pending()).await;
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream
        .write_all(b"GET /ticks HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(answer.contains("tick 4"), "{answer}");
}
