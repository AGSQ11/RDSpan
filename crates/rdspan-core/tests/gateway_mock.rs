//! In-process fake RD Gateway (MS-TSGU over two HTTP connections held in memory).
//!
//! Proves that `Transport::Gateway` completes the tunnel handshake (handshake, tunnel
//! create, tunnel authorize, channel create), carries bytes written by our side to the
//! gateway as DATA packets, delivers gateway bytes to our reads, and works under the
//! same `TokioFramed` wrapper `engine::connect` uses. The production TLS / HTTP
//! authentication path (`connect_gateway`) needs a TLS listener and is not covered; no
//! real RD Gateway was available.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use ironrdp_mstsgu::GwConnectTarget;
use ironrdp_mstsgu::test_support::GatewayTransport;
use ironrdp_tokio::FramedWrite as _;
use rdspan_core::engine::gateway::Transport;
use tokio::io::AsyncReadExt as _;
use tokio::sync::mpsc;

type TestBody = BoxBody<Bytes, Infallible>;

fn packet(ty: u16, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(8 + payload.len()).expect("length");
    let mut p = Vec::new();
    p.extend(ty.to_le_bytes());
    p.extend([0, 0]);
    p.extend(len.to_le_bytes());
    p.extend(payload);
    p
}

fn data_packet(data: &[u8]) -> Vec<u8> {
    let mut payload = u16::try_from(data.len())
        .expect("len")
        .to_le_bytes()
        .to_vec();
    payload.extend(data);
    packet(10, &payload)
}

fn handshake_response() -> [u8; 10] {
    [0, 0, 0, 0, 1, 0, 0, 0, 0, 0]
}

fn tunnel_response() -> Vec<u8> {
    let mut r = vec![0, 0];
    r.extend(0u32.to_le_bytes());
    r.extend([0, 0, 0, 0]);
    r
}

fn target() -> GwConnectTarget {
    GwConnectTarget {
        gw_endpoint: "gateway.test:443".into(),
        gw_user: "user".into(),
        gw_pass: "pass".into(),
        smart_card: None,
        server: "rdp.test".into(),
    }
}

fn ok(body: Body) -> Response<TestBody> {
    let mut r = Response::new(body);
    *r.status_mut() = StatusCode::OK;
    r
}

type Body = TestBody;

/// IN side: records the packet types seen (in order) and forwards DATA payloads.
async fn in_server(
    stream: tokio::io::DuplexStream,
    types: Arc<Mutex<Vec<u16>>>,
    data: mpsc::UnboundedSender<Vec<u8>>,
) {
    let service = service_fn(move |mut req: Request<hyper::body::Incoming>| {
        let types = Arc::clone(&types);
        let data = data.clone();
        async move {
            assert_eq!(req.method(), "RDG_IN_DATA");
            if req.headers().get("content-type").is_none() {
                return Ok::<_, Infallible>(ok(Full::new(Bytes::new()).boxed()));
            }
            let mut buf: Vec<u8> = Vec::new();
            while let Some(Ok(frame)) = req.body_mut().frame().await {
                let Ok(chunk) = frame.into_data() else {
                    continue;
                };
                buf.extend_from_slice(&chunk);
                while buf.len() >= 8 {
                    let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                    if buf.len() < len {
                        break;
                    }
                    let pkt: Vec<u8> = buf.drain(..len).collect();
                    let ty = u16::from_le_bytes([pkt[0], pkt[1]]);
                    types.lock().expect("lock").push(ty);
                    if ty == 10 {
                        let n = u16::from_le_bytes([pkt[8], pkt[9]]) as usize;
                        let _ = data.send(pkt[10..10 + n].to_vec());
                    }
                }
            }
            Ok(ok(Full::new(Bytes::new()).boxed()))
        }
    });
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

/// OUT side: a streaming response fed from `rx`.
async fn out_server(stream: tokio::io::DuplexStream, rx: mpsc::Receiver<Bytes>) {
    let rx = Arc::new(Mutex::new(Some(rx)));
    let service = service_fn(move |req: Request<hyper::body::Incoming>| {
        let rx = rx.lock().expect("lock").take();
        async move {
            assert_eq!(req.method(), "RDG_OUT_DATA");
            let Some(mut rx) = rx else {
                panic!("single OUT request expected");
            };
            let body = StreamBody::new(stream::poll_fn(move |cx| {
                rx.poll_recv(cx)
                    .map(|d| d.map(|d| Ok::<_, Infallible>(Frame::data(d))))
            }))
            .boxed();
            Ok::<_, Infallible>(ok(body))
        }
    });
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

#[tokio::test]
async fn tunnel_carries_bytes_both_ways() {
    let (out_client, out_srv) = tokio::io::duplex(65536);
    let (in_client, in_srv) = tokio::io::duplex(65536);
    let (out_tx, out_rx) = mpsc::channel::<Bytes>(8);
    let (data_tx, mut data_rx) = mpsc::unbounded_channel();
    let types = Arc::new(Mutex::new(Vec::new()));

    let mut first = vec![0u8; 10];
    first.extend(packet(2, &handshake_response()));
    first.extend(packet(5, &tunnel_response()));
    first.extend(packet(7, &[0; 8]));
    first.extend(packet(9, &[0; 8]));
    out_tx.send(Bytes::from(first)).await.expect("send setup");

    let out_task = tokio::spawn(out_server(out_srv, out_rx));
    let in_task = tokio::spawn(in_server(in_srv, Arc::clone(&types), data_tx));

    let transport = GatewayTransport::connect(out_client, in_client)
        .await
        .expect("transport");
    let client = transport
        .connect_tunnel(target(), "rdspan-test", 3390, None)
        .await
        .expect("tunnel");
    assert!(client.tunnel_policy().redirection_flags.is_none());

    // Same wrapper the engine uses: Transport inside TokioFramed.
    let mut framed = ironrdp_tokio::TokioFramed::new(Transport::Gateway(Box::new(client)));
    assert_eq!(
        framed.get_inner().0.kind(),
        "RD Gateway (HTTPS WebSocket/HTTP)"
    );

    // our side -> gateway
    framed
        .write_all(b"X.224 connection request")
        .await
        .expect("write");
    let got = tokio::time::timeout(Duration::from_secs(2), data_rx.recv())
        .await
        .expect("data arrives")
        .expect("data");
    assert_eq!(got, b"X.224 connection request");

    // gateway -> our side
    out_tx
        .send(Bytes::from(data_packet(b"X.224 connection confirm")))
        .await
        .expect("send data");
    let (mut inner, _leftover) = framed.into_inner();
    let mut buf = [0u8; 24];
    tokio::time::timeout(Duration::from_secs(2), inner.read_exact(&mut buf))
        .await
        .expect("read in time")
        .expect("read");
    assert_eq!(&buf, b"X.224 connection confirm");

    // setup order seen by the gateway: handshake(1), tunnel create(4), tunnel authorize(6),
    // channel create(8), then DATA(10)
    assert_eq!(*types.lock().expect("lock"), [1, 4, 6, 8, 10]);

    drop(inner);
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), in_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), out_task).await;
}
